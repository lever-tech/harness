//! Reading the log its writer appends to, without a lock, for the runtime
//! that answers its views: only whole lines through the length the runtime
//! applied are read, in steps of one bounded allowance.
use super::{HEADER_LIMIT, LOG, RECORD_LIMIT, physical};
use crate::file::{self, Directory, Open};
use lh_core::error::{Error, Result};
use lh_core::json;
use lh_core::projection::{FRAGMENT_BYTES, Fragment, Source};
use lh_core::record::Record;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

/// The items and encoded bytes one step takes across records and live
/// lines. A record larger than the whole allowance comes alone, in parts.
pub const CHUNK_RECORDS: usize = 256;
pub const CHUNK_BYTES: u64 = 2 * 1024 * 1024;

/// One allowance for a whole step, live lines included.
pub struct Budget {
    records: usize,
    bytes: u64,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            records: CHUNK_RECORDS,
            bytes: CHUNK_BYTES,
        }
    }
}
impl Budget {
    pub fn full(&self) -> bool {
        self.records == 0 || self.bytes == 0
    }
    fn fresh(&self) -> bool {
        (self.records, self.bytes) == (CHUNK_RECORDS, CHUNK_BYTES)
    }
    /// Spends `bytes` on one item; false when the allowance cannot take it.
    pub fn take(&mut self, bytes: u64) -> bool {
        if self.full() || bytes > self.bytes {
            return false;
        }
        self.records -= 1;
        self.bytes -= bytes;
        true
    }
}

/// What one read of the log found: its records, each with the log length it
/// ends at, the length read to, and whether the next record is too large for
/// any allowance and must be read in [`part`]s.
#[derive(Default)]
pub struct Records {
    pub records: Vec<(u64, Record)>,
    pub end: u64,
    pub large: bool,
}

/// The log at `path`, positioned at `from`, which must be a line's start,
/// when there is anything up to `through` to read. A log that is shorter, or
/// gone, no longer goes on from what was read: `SessionChanged`.
fn open(path: &Path, from: u64, through: u64) -> Result<physical::File> {
    let changed = || Error::new("SessionChanged");
    let dir = file::missing(Directory::open(path))?.ok_or_else(changed)?;
    let log = file::missing(dir.file(LOG, Open::Read))?.ok_or_else(changed)?;
    let mut log = physical::File::new(log, &path.join(LOG), physical::Kind::Journal);
    if from > through || log.metadata()?.len() < through {
        return Err(changed());
    }
    if from > 0 {
        let mut before = [0u8];
        log.seek(SeekFrom::Start(from - 1))?;
        log.read_exact(&mut before)?;
        if before != *b"\n" {
            return Err(changed());
        }
    }
    log.seek(SeekFrom::Start(from))?;
    Ok(log)
}

/// The records after log length `from` through `through`, a line end the
/// runtime applied, as many as `budget` takes. At zero the header is checked
/// and skipped.
pub fn records(path: &Path, from: u64, through: u64, budget: &mut Budget) -> Result<Records> {
    let mut read = Records {
        end: from,
        ..Records::default()
    };
    if from == through || budget.full() {
        return Ok(read);
    }
    let mut reader = BufReader::new(open(path, from, through)?.take(through - from));
    while read.end < through && !budget.full() {
        let header = read.end == 0;
        let limit = if header { HEADER_LIMIT } else { RECORD_LIMIT };
        let room = limit.min(budget.bytes as usize);
        let line = file::line(&mut reader, room + 1)?;
        if line.len() > room {
            if header && room == limit {
                return Err(Error::new("RecordLimit"));
            }
            read.large = !header && budget.fresh();
            break;
        }
        if line.last() != Some(&b'\n') {
            return Err(Error::new("SessionChanged"));
        }
        read.end += line.len() as u64;
        if header {
            super::parse_header(&line)?;
        } else {
            budget.take(line.len() as u64);
            read.records.push((read.end, json::parse(&line)?));
        }
    }
    Ok(read)
}

/// Up to one fragment of the record line at `start`, from `offset`; the last
/// one stops before the line's end, so the whole record is at most
/// [`RECORD_LIMIT`] bytes and ends at `start` plus its length plus one.
pub fn part(path: &Path, start: u64, offset: u64, through: u64) -> Result<Fragment> {
    let from = start.saturating_add(offset);
    let mut log = open(path, start, through)?;
    log.seek(SeekFrom::Start(from))?;
    let room = (FRAGMENT_BYTES as u64).min(through.saturating_sub(from));
    let mut bytes = Vec::new();
    log.take(room).read_to_end(&mut bytes)?;
    let line = bytes.iter().position(|byte| *byte == b'\n');
    if line.is_none() && bytes.len() as u64 != FRAGMENT_BYTES as u64 {
        return Err(Error::new("SessionChanged"));
    }
    bytes.truncate(line.unwrap_or(bytes.len()));
    let end = offset + bytes.len() as u64;
    if end > RECORD_LIMIT as u64 {
        return Err(Error::new("RecordLimit"));
    }
    Ok(Fragment {
        revision: [0, 0],
        index: 0,
        source: Source {
            start,
            end: start,
            slot: 0,
        },
        offset,
        bytes,
        next: line.is_none().then_some(end),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::VERSION;
    use lh_core::record::Settings;
    use lh_testkit::tempdir;
    use std::io::Write;

    fn write_log(path: &Path, bytes: &[u8]) {
        let directory = Directory::open(path).unwrap();
        let mut log = directory.file(LOG, Open::Either).unwrap();
        log.set_len(0).unwrap();
        log.write_all(bytes).unwrap();
    }
    fn line(value: &impl serde::Serialize) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        bytes
    }
    fn header(version: u64) -> Vec<u8> {
        line(&serde_json::json!({"type":"session", "version":version,
            "environment":["/bin/sh","-c"], "created_ms":0}))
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
    fn records_come_in_bounded_batches_without_losing_any() {
        let tmp = tempdir();
        let mut bytes = header(VERSION);
        for index in 0..300 {
            bytes.extend(line(&settings(&index.to_string())));
        }
        write_log(tmp.path(), &bytes);
        let end = bytes.len() as u64;
        let first = records(tmp.path(), 0, end, &mut Budget::default()).unwrap();
        assert_eq!(first.records.len(), CHUNK_RECORDS);
        assert!(first.end < end && !first.large);
        let rest = records(tmp.path(), first.end, end, &mut Budget::default()).unwrap();
        assert_eq!(rest.records.len(), 300 - CHUNK_RECORDS);
        assert_eq!(rest.end, end);
        let mut spent = Budget::default();
        assert!(spent.take(CHUNK_BYTES));
        let none = records(tmp.path(), 0, end, &mut spent).unwrap();
        assert!(none.records.is_empty() && none.end == 0 && !none.large);
    }

    #[test]
    fn an_unsupported_header_is_refused() {
        let tmp = tempdir();
        let bytes = header(VERSION - 1);
        write_log(tmp.path(), &bytes);
        let read = records(tmp.path(), 0, bytes.len() as u64, &mut Budget::default());
        assert_eq!(read.err().unwrap().name(), "UnsupportedVersion");
    }

    #[test]
    fn a_record_larger_than_a_step_is_read_alone_in_parts() {
        let tmp = tempdir();
        let mut bytes = header(VERSION);
        let start = bytes.len() as u64;
        let large = settings(&"x".repeat(CHUNK_BYTES as usize + FRAGMENT_BYTES / 2));
        bytes.extend(line(&large));
        let end = bytes.len() as u64;
        write_log(tmp.path(), &bytes);
        // After a smaller record the step stops before it, spending nothing.
        let mut used = Budget::default();
        assert!(used.take(1));
        let deferred = records(tmp.path(), start, end, &mut used).unwrap();
        assert!(deferred.records.is_empty() && !deferred.large);
        let read = records(tmp.path(), start, end, &mut Budget::default()).unwrap();
        assert!(read.records.is_empty() && read.large);
        assert_eq!(read.end, start);
        let (mut whole, mut offset) = (Vec::new(), 0);
        loop {
            let fragment = part(tmp.path(), start, offset, end).unwrap();
            assert_eq!(fragment.offset, offset);
            assert!(fragment.bytes.len() <= FRAGMENT_BYTES);
            whole.extend(&fragment.bytes);
            match fragment.next {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(start + whole.len() as u64 + 1, end);
        let read = json::parse::<Record>(&whole).unwrap();
        assert!(
            matches!((read, large), (Record::Settings(a), Record::Settings(b)) if a.name == b.name)
        );
        // A part never reads past the applied end.
        assert!(part(tmp.path(), start, 0, end - 1).is_ok());
        let cut = part(tmp.path(), start, offset, end - 1);
        assert_eq!(cut.err().unwrap().name(), "SessionChanged");
    }
}
