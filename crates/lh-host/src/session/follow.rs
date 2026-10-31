//! Following a log as other processes append to it, without a lock: only
//! whole lines are read, so a record still being written waits for the next
//! read.
use super::live::{Line, Reader};
use super::{HEADER_LIMIT, LOG, RECORD_LIMIT};
use crate::client::Status;
use crate::file::{self, Directory, Open};
use lh_core::error::{Error, Result};
use lh_core::json;
use lh_core::record::{Frame, Record, Settings};
use std::{
    collections::VecDeque,
    io::{BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
};

/// The most records, and the bytes, one read of a log returns, plus at most
/// one valid record larger than that: what a reader that fell behind takes
/// at a time.
pub const CHUNK_RECORDS: usize = 256;
pub const CHUNK_BYTES: u64 = 2 * 1024 * 1024;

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
            // A reader can be stalled while the log grows. Return bounded
            // batches, including at most one oversized valid record.
            if records.len() >= CHUNK_RECORDS || bytes - self.bytes >= CHUNK_BYTES {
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

/// One thing a view reads, in the order the session wrote it.
// A record is the common item and lives only until it is folded, so boxing
// it saves nothing.
#[allow(clippy::large_enum_variant)]
pub enum Item {
    /// A record of the log, with the log length it ends at.
    Record { end: u64, record: Record },
    /// A line of the followed run's live file, with the offset in that file
    /// it ends at.
    Live { offset: u64, line: Line },
}
/// What one read of a [`Follower`] found: the next bounded chunk, and
/// whether more stands ready under the same answer.
pub struct Followed {
    pub items: Vec<Item>,
    pub more: bool,
}

/// The one way a view follows a session another process writes: its log for
/// what is durable, and the live file of the run the runtime names for what
/// that run reports while it runs. The terminal UI, the server and `lh run`
/// each hold one per reader.
///
/// One ordering rule: each live line stands after the log length it was
/// written at, so the records up to it come first. Both files are read only
/// as far as the runtime's answer covers: a line past the answer's log length
/// waits for the next answer, and while a live file is followed the log is
/// read to that length. Without one, the log is read to its end, which also
/// holds what a view wrote itself.
pub struct Follower {
    path: PathBuf,
    log: Follow,
    /// The log length the view's own reading began at: a live line written
    /// before it is what the records it read already hold.
    start: u64,
    live: Option<(u64, Reader)>,
    /// Lines read past the answer's log length, in file order.
    held: VecDeque<(u64, Line)>,
    /// The offset in the open live file this view has taken lines through.
    taken: u64,
    /// A run's live file and the offset a reconnecting view resumes it at.
    resume: Option<(u64, u64)>,
    /// The last run whose live file was read to its end, or found absent
    /// after the run was over: it is not opened again.
    ended: Option<u64>,
    /// The one run a caller follows, and nothing of the log past what the
    /// runtime's answer covers.
    only: Option<u64>,
}
impl Follower {
    /// Follows the session at `path` from log length `log`; at zero the
    /// header is checked and skipped.
    pub fn new(path: &Path, log: u64) -> Self {
        let mut follow = Follow::new(path, log);
        follow.header = true;
        Self {
            path: path.to_owned(),
            log: follow,
            start: log,
            live: None,
            held: VecDeque::new(),
            taken: 0,
            resume: None,
            ended: None,
            only: None,
        }
    }
    /// Follows run `run` alone, whatever else runs, and reads the log only
    /// through what each answer covers: a caller that admitted that run
    /// sees none of a successor's.
    pub fn only(mut self, run: u64) -> Self {
        self.only = Some(run);
        self
    }
    /// A view that read run `run`'s live file through `offset` goes on
    /// from there, if that run's file is the one it opens.
    pub fn resume(mut self, run: u64, offset: u64) -> Self {
        self.resume = Some((run, offset));
        self
    }
    /// The log length read.
    pub fn bytes(&self) -> u64 {
        self.log.bytes
    }
    /// The run whose live file is open, and the offset in it this view has
    /// taken lines through.
    pub fn live(&self) -> Option<(u64, u64)> {
        self.live.as_ref().map(|(run, _)| (*run, self.taken))
    }
    /// The last run whose live file this view read to its end.
    pub fn ended(&self) -> Option<u64> {
        self.ended
    }
    /// This view wrote `range` of the log itself, so it need not read it,
    /// unless the log grew elsewhere first.
    pub fn wrote(&mut self, range: Range<u64>) {
        self.log.wrote(range);
    }
    /// The next chunk the runtime's answer `status` covers, from the runtime
    /// `incarnation`. `None` when the log no longer goes on from what was
    /// read: the view reads the session again.
    pub fn read(&mut self, incarnation: &str, status: &Status) -> Result<Option<Followed>> {
        let cutoff = status.seen.unwrap_or(self.log.bytes);
        // The run whose lines the log does not hold yet: the one working,
        // else the one that ended last, whose closing lines a view that was
        // not looking still reads.
        let wanted = self
            .only
            .or(status.busy)
            .or_else(|| status.ended.as_ref().map(|failure| failure.run))
            .or_else(|| status.failure.as_ref().map(|failure| failure.run));
        // A run that has not ended may still create its file.
        let only = self.only;
        let ended = |run: u64| match only {
            Some(_) => status
                .ended
                .as_ref()
                .is_some_and(|failure| failure.run == run),
            None => status.busy != Some(run),
        };
        let mut items = Vec::new();
        loop {
            if let Some((run, _)) = &self.live
                && self.held.is_empty()
                && (wanted != Some(*run) || (only.is_some() && ended(*run)))
            {
                // A run no longer wanted, or over, has written all it will:
                // what its file holds now is all it holds, and a file it
                // never closed is never closed.
                let run = *run;
                self.take(run)?;
                if self.held.is_empty() {
                    self.close(run);
                }
            }
            if self.live.is_none()
                && let Some(run) = wanted.filter(|run| Some(*run) != self.ended)
            {
                let pending = !ended(run);
                self.open(incarnation, run, pending)?;
            }
            let Some((run, _)) = &self.live else {
                break;
            };
            let run = *run;
            if self.held.is_empty() {
                self.take(run)?;
            }
            let Some((offset, line)) = self.held.pop_front() else {
                break;
            };
            if line.at > cutoff {
                self.held.push_front((offset, line));
                break;
            }
            self.taken = offset;
            // Every record the line followed comes before it, however many
            // chunks they take.
            while line.at > self.log.bytes {
                let before = self.log.bytes;
                if !self.records(Some(line.at), &mut items)? {
                    return Ok(None);
                }
                if self.log.bytes == before {
                    return Err(Error::new("SessionChanged"));
                }
            }
            if line.kind.ends() {
                self.close(run);
            } else if line.run == run && line.at >= self.start {
                items.push(Item::Live { offset, line });
            }
            if items.len() >= CHUNK_RECORDS {
                return Ok(Some(Followed { items, more: true }));
            }
        }
        let end = (self.live.is_some() || self.only.is_some()).then_some(cutoff);
        if !self.records(end, &mut items)? {
            return Ok(None);
        }
        let more = items.len() >= CHUNK_RECORDS || end.is_some_and(|end| end > self.log.bytes);
        Ok(Some(Followed { items, more }))
    }
    /// The next lines of the open file, unless some wait already.
    fn take(&mut self, run: u64) -> Result<()> {
        if let Some((open, reader)) = self.live.as_mut()
            && *open == run
        {
            self.held.extend(reader.read()?);
        }
        Ok(())
    }
    fn open(&mut self, incarnation: &str, run: u64, pending: bool) -> Result<()> {
        // The session may not exist yet: an admitted turn creates it.
        let reader = match file::missing(Directory::open(&self.path))? {
            Some(dir) => Reader::open(&dir, &lh_core::live::file_name(incarnation, run))?,
            None => None,
        };
        match reader {
            Some(mut reader) => {
                self.taken = 0;
                if let Some((resumed, offset)) = self.resume.take()
                    && resumed == run
                {
                    reader.skip(offset);
                    self.taken = offset;
                }
                self.live = Some((run, reader));
            }
            // A run that is over and left no file has nothing to read.
            None if !pending => self.ended = Some(run),
            None => {}
        }
        Ok(())
    }
    fn close(&mut self, run: u64) {
        self.live = None;
        self.held.clear();
        self.ended = Some(run);
    }
    /// The log's records through `end`, or the next chunk to its end; false
    /// when it no longer goes on from what was read.
    fn records(&mut self, end: Option<u64>, items: &mut Vec<Item>) -> Result<bool> {
        let read = match end {
            Some(end) if end <= self.log.bytes => return Ok(true),
            Some(end) => self.log.read_bounded(Some(end)),
            None => self.log.read(),
        };
        let Some(records) = read? else {
            return Ok(false);
        };
        items.extend((records.into_iter()).map(|(end, record)| Item::Record { end, record }));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::VERSION;
    use lh_core::record::Outcome;
    use lh_testkit::tempdir;
    use std::{fs, io::Write};
    fn write_log(path: &Path, bytes: &[u8]) {
        let directory = Directory::open(path).unwrap();
        let mut log = directory.file(LOG, Open::Either).unwrap();
        log.set_len(0).unwrap();
        log.write_all(bytes).unwrap();
    }
    fn header(version: u64) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec(&serde_json::json!({"type":"session", "version":version,
            "environment":["/bin/sh","-c"], "created_ms":0}))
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
            environment: None,
        })
    }
    #[test]
    fn scripted_intervals_skip_validated_header_and_never_read_the_successor() {
        let tmp = tempdir();
        let mut bytes = header(VERSION);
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
        let mut bytes = header(VERSION);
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
        write_log(tmp.path(), &header(VERSION - 1));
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
        let mut bytes = header(VERSION);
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
