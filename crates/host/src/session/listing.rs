//! Retained, bounded listing probes. Unknown is not an absent fact. Reverse
//! and forward cursors consume a finite captured file, never a History.
use super::{Listing, SEEN};
use crate::file::{Directory, Open};
use crate::session::physical::{File, Kind};
use crate::{
    file,
    session::{HEADER_LIMIT, LOG, Record, Settings, parse_header},
};
use lh_core::error::{Error, Result};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::Metadata,
    io::{BufReader, Read},
    os::unix::fs::{FileExt, MetadataExt},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

pub(super) const ROWS: usize = 128;
const CACHE_BYTES: usize = 8 * 1024 * 1024;
const SCAN_BYTES: usize = 64 * 1024;
const STEP_BYTES: usize = 2 * 1024 * 1024;
const STEP_RECORDS: usize = 256;
const LABEL_BYTES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Stamp {
    fn of(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}
/// A step charges actual returned bytes, including alignment/candidate rereads.
struct Budget {
    left: usize,
    read: u64,
}
impl Budget {
    fn at(&mut self, f: &File, start: u64, n: usize) -> Result<Option<Vec<u8>>> {
        if n > self.left {
            return Ok(None);
        }
        let mut bytes = vec![0; n];
        let mut done = 0;
        while done < n {
            let got = f.read_at(&mut bytes[done..], start + done as u64)?;
            self.left -= got;
            self.read += got as u64;
            if got == 0 {
                return Err(Error::new("SessionChanged"));
            }
            done += got;
        }
        Ok(Some(bytes))
    }
}
struct Facts {
    stamp: Stamp,
    header_end: u64,
    created: u64,
    settings: Option<Settings>,
    settings_known: bool,
    ended: Option<(bool, u64)>,
    ended_known: bool,
    label: Option<String>,
    label_known: bool,
    reverse: u64,
    reverse_end: Option<u64>,
    reverse_slab: Vec<u8>,
    reverse_base: u64,
    pending: Option<(u64, u64)>,
    forward: u64,
    forward_start: u64,
    forward_slab: Vec<u8>,
    forward_index: usize,
    forward_pending: Option<(u64, u64)>,
    uncertain_back: bool,
    uncertain_front: bool,
    touched: u64,
}
impl Facts {
    fn new(log: &File, stamp: Stamp, touched: u64, read: &Cell<u64>) -> Result<Self> {
        // Exactly the requested header bound: BufReader cannot overread body
        // bytes beyond the independent allowance.
        let mut input = BufReader::new(crate::session::CountRead(
            log.take((HEADER_LIMIT + 1) as u64),
            read,
        ));
        let line = file::line(&mut input, HEADER_LIMIT + 1)?;
        if line.len() > HEADER_LIMIT || line.last() != Some(&b'\n') {
            return Err(Error::new("InvalidSession"));
        }
        let header = parse_header(&line)?;
        let header_end = line.len() as u64;
        Ok(Self {
            stamp,
            header_end,
            created: header.created_ms,
            settings: None,
            settings_known: false,
            ended: None,
            ended_known: false,
            label: None,
            label_known: false,
            reverse: stamp.len,
            reverse_end: None,
            reverse_slab: Vec::new(),
            reverse_base: stamp.len,
            pending: None,
            forward: header_end,
            forward_start: header_end,
            forward_slab: Vec::new(),
            forward_index: 0,
            forward_pending: None,
            uncertain_back: false,
            uncertain_front: false,
            touched,
        })
    }
    fn weight(&self) -> usize {
        self.reverse_slab.capacity()
            + self.forward_slab.capacity()
            + self.label.as_ref().map_or(0, String::len)
            + self.settings.as_ref().map_or(0, |s| {
                s.profile.len()
                    + s.name.as_ref().map_or(0, String::len)
                    + s.shell.as_ref().map_or(0, |a| a.bytes())
            })
            + 512
    }
    fn back_span(
        &mut self,
        log: &File,
        budget: &mut Budget,
        scan: &mut usize,
    ) -> Result<Option<(u64, u64)>> {
        if let Some(span) = self.pending.take() {
            return Ok(Some(span));
        }
        loop {
            if let Some(byte) = self.reverse_slab.pop() {
                let at = self.reverse_base + self.reverse_slab.len() as u64;
                if byte == b'\n' {
                    let end = self.reverse_end.replace(at + 1);
                    if let Some(end) = end {
                        return Ok(Some((at + 1, end)));
                    }
                }
                continue;
            }
            if self.reverse == self.header_end {
                return Ok(self
                    .reverse_end
                    .take()
                    .filter(|end| *end > self.header_end)
                    .map(|end| (self.header_end, end)));
            }
            let n = (self.reverse - self.header_end).min((*scan).min(SCAN_BYTES) as u64) as usize;
            if n == 0 {
                return Ok(None);
            }
            let start = self.reverse - n as u64;
            let Some(bytes) = budget.at(log, start, n)? else {
                return Ok(None);
            };
            self.reverse = start;
            self.reverse_base = start;
            self.reverse_slab = bytes;
            *scan -= n;
        }
    }
    fn back(&mut self, log: &File, budget: &mut Budget) -> Result<()> {
        // Read SCAN_BYTES at a time, up to one step's bytes per call.
        let mut scan = STEP_BYTES;
        for _ in 0..STEP_RECORDS {
            if self.settings_known && self.ended_known {
                break;
            }
            let Some((start, end)) = self.back_span(log, budget, &mut scan)? else {
                break;
            };
            let n = usize::try_from(end - start).map_err(|_| Error::new("RecordLimit"))?;
            if n > STEP_BYTES {
                self.uncertain_back = true;
                continue;
            }
            let Some(bytes) = budget.at(log, start, n)? else {
                self.pending = Some((start, end));
                break;
            };
            match lh_core::json::parse::<Record>(&bytes) {
                Ok(Record::Settings(s)) if !self.settings_known && s.valid() => {
                    // An unparsed newer giant/damaged line might contain a
                    // later fact. Never label this older one authoritative.
                    if !self.uncertain_back {
                        self.settings = Some(s);
                        self.settings_known = true;
                    }
                }
                Ok(Record::Started { .. }) if !self.ended_known => {
                    if !self.uncertain_back {
                        self.ended = Some((false, end));
                        self.ended_known = true;
                    }
                }
                Ok(Record::Done { .. }) if !self.ended_known => {
                    if !self.uncertain_back {
                        self.ended = Some((true, end));
                        self.ended_known = true;
                    }
                }
                Ok(_) => {}
                Err(_) => self.uncertain_back = true,
            }
        }
        if self.reverse == self.header_end
            && self.reverse_slab.is_empty()
            && self.reverse_end.is_none()
            && self.pending.is_none()
            && !self.uncertain_back
        {
            self.settings_known = true;
            self.ended_known = true;
        }
        Ok(())
    }
    fn front(&mut self, log: &File, budget: &mut Budget) -> Result<()> {
        if self.label_known {
            return Ok(());
        }
        // Read SCAN_BYTES at a time, up to one step's bytes per call.
        let mut scan = STEP_BYTES;
        for _ in 0..STEP_RECORDS {
            let span = if let Some(span) = self.forward_pending.take() {
                Some(span)
            } else {
                loop {
                    if self.forward_index < self.forward_slab.len() {
                        let byte = self.forward_slab[self.forward_index];
                        self.forward_index += 1;
                        self.forward += 1;
                        if byte == b'\n' {
                            let start = self.forward_start;
                            self.forward_start = self.forward;
                            break Some((start, self.forward));
                        }
                    } else {
                        let n = (self.stamp.len - self.forward).min(scan.min(SCAN_BYTES) as u64)
                            as usize;
                        if n == 0 {
                            break None;
                        }
                        let Some(bytes) = budget.at(log, self.forward, n)? else {
                            break None;
                        };
                        self.forward_slab = bytes;
                        self.forward_index = 0;
                        scan -= n;
                    }
                }
            };
            let Some((start, end)) = span else { break };
            let n = usize::try_from(end - start).map_err(|_| Error::new("RecordLimit"))?;
            if n > STEP_BYTES {
                self.uncertain_front = true;
                continue;
            }
            let Some(bytes) = budget.at(log, start, n)? else {
                self.forward_pending = Some((start, end));
                break;
            };
            match lh_core::json::parse::<Record>(&bytes) {
                Ok(Record::Message { message, .. }) if message.typed() => {
                    if !self.uncertain_front {
                        let text = message.content.as_deref().unwrap_or("");
                        self.label = Some(lh_core::text::escape(
                            lh_core::text::prefix(text, LABEL_BYTES),
                            &[],
                        ));
                        self.label_known = true;
                    }
                    break;
                }
                Ok(_) => {}
                Err(_) => self.uncertain_front = true,
            }
        }
        if self.forward == self.stamp.len && self.forward_pending.is_none() && !self.uncertain_front
        {
            self.label_known = true
        }
        Ok(())
    }
}
enum Cached {
    Ready(Box<Facts>),
    Failed {
        stamp: Stamp,
        touched: u64,
        error: Error,
        bytes: usize,
    },
}
impl Cached {
    fn stamp(&self) -> Stamp {
        match self {
            Self::Ready(f) => f.stamp,
            Self::Failed { stamp, .. } => *stamp,
        }
    }
    fn weight(&self) -> usize {
        match self {
            Self::Ready(f) => f.weight(),
            Self::Failed { bytes, .. } => *bytes,
        }
    }
    fn touched(&self) -> u64 {
        match self {
            Self::Ready(f) => f.touched,
            Self::Failed { touched, .. } => *touched,
        }
    }
}
#[derive(Default)]
struct Cache {
    entries: BTreeMap<PathBuf, Cached>,
    clock: u64,
    /// Actual bytes returned by this cache instance's readers, even on errors.
    read: u64,
}
impl Cache {
    fn trim(&mut self) {
        while self.entries.len() > ROWS
            || self
                .entries
                .iter()
                .map(|(p, f)| f.weight() + p.as_os_str().len())
                .sum::<usize>()
                > CACHE_BYTES
        {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, f)| f.touched())
                .map(|(p, _)| p.clone());
            let Some(oldest) = oldest else { break };
            self.entries.remove(&oldest);
        }
    }
}
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

pub(super) fn row(id: String, path: PathBuf) -> Result<Listing> {
    let mut cache = lh_core::lock(CACHE.get_or_init(Default::default));
    row_cached(&mut cache, id, path)
}
fn row_cached(cache: &mut Cache, id: String, path: PathBuf) -> Result<Listing> {
    let result = (|| {
        let dir = Directory::open(&path)?;
        let log = File::new(dir.file(LOG, Open::Read)?, &path.join(LOG), Kind::Journal);
        let metadata = log.metadata()?;
        let stamp = Stamp::of(&metadata);
        cache.clock = cache.clock.wrapping_add(1);
        let touched = cache.clock;
        let header_read = Cell::new(0);
        if cache.entries.get(&path).is_none_or(|f| f.stamp() != stamp) {
            let result = Facts::new(&log, stamp, touched, &header_read);
            cache.read += header_read.get();
            let cached = match result {
                Ok(facts) => Cached::Ready(Box::new(facts)),
                Err(error) => Cached::Failed {
                    stamp,
                    touched,
                    bytes: error.report(false).len() + 128,
                    error,
                },
            };
            cache.entries.insert(path.clone(), cached);
        }
        let facts = match cache.entries.get_mut(&path).expect("inserted facts") {
            Cached::Ready(facts) => facts,
            Cached::Failed {
                touched: at, error, ..
            } => {
                *at = touched;
                let error = error.clone();
                return Err(error);
            }
        };
        facts.touched = touched;
        let mut budget = Budget {
            left: STEP_BYTES,
            read: 0,
        };
        let result = facts.back(&log, &mut budget).and_then(|()| {
            if facts.settings_known && facts.settings.as_ref().is_none_or(|s| s.name.is_none()) {
                facts.front(&log, &mut budget)?;
            }
            Ok(())
        });
        cache.read += budget.read;
        result?;
        if Stamp::of(&log.metadata()?) != stamp {
            cache.entries.remove(&path);
            return Err(Error::new("SessionChanged"));
        }
        let (seen, seen_read_bytes) = seen(&dir);
        let busy = false; // Inventory overlays runtime activity after all bounded disk probes.
        let modified_ms = (metadata.mtime().max(0) as u64)
            .saturating_mul(1000)
            .saturating_add(metadata.mtime_nsec().max(0) as u64 / 1_000_000);
        let row = Listing {
            id,
            path: path.clone(),
            created_ms: facts.created,
            modified_ms,
            settings: facts.settings.clone(),
            settings_known: facts.settings_known,
            label: facts.label.clone(),
            label_known: facts.label_known,
            busy,
            bytes: stamp.len,
            done: !busy
                && facts
                    .ended
                    .is_some_and(|(done, end)| done && seen != Some(end)),
            complete: facts.settings_known
                && facts.ended_known
                && (facts.settings.as_ref().is_some_and(|s| s.name.is_some()) || facts.label_known),
            read_bytes: budget.read,
            header_read_bytes: header_read.get(),
            seen_read_bytes,
        };
        Ok(row)
    })();
    cache.trim();
    result
}
fn seen(dir: &Directory) -> (Option<u64>, u64) {
    let read = Cell::new(0);
    let result = (|| {
        let input = File::new(
            dir.file(SEEN, Open::Read).ok()?,
            &dir.path().join(SEEN),
            Kind::Marker,
        )
        .take(32);
        let mut input = crate::session::CountRead(input, &read);
        let mut text = String::new();
        input.read_to_string(&mut text).ok()?;
        text.parse().ok()
    })();
    (result, read.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    /// Writes `value` as the journal would: a record's `type` first.
    fn append(log: &mut std::fs::File, value: serde_json::Value) -> u64 {
        let bytes = match serde_json::from_value::<Record>(value.clone()) {
            Ok(record) => serde_json::to_vec(&record),
            Err(_) => serde_json::to_vec(&value),
        }
        .unwrap();
        log.write_all(&bytes).unwrap();
        log.write_all(b"\n").unwrap();
        log.metadata().unwrap().len()
    }
    #[test]
    fn an_unchanged_complete_row_reads_no_log_bytes_but_seen_is_live() {
        let dir = lh_testkit::tempdir();
        let path = dir.path().to_owned();
        let directory = Directory::open(&path).unwrap();
        let mut log = directory.file(LOG, Open::New).unwrap();
        append(
            &mut log,
            json!({"type":"session","version":crate::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":1}),
        );
        append(
            &mut log,
            json!({"type":"settings","name":null,"profile":"fixture","effort":null,"shell":null}),
        );
        append(
            &mut log,
            json!({"type":"accepted","input":1,"client":"client","id":1,"text":"hidden sentinel","at_ms":0}),
        );
        append(
            &mut log,
            json!({"type":"message","message":{"role":"assistant","content":"not the label","prompt":"checkpoint"}}),
        );
        append(
            &mut log,
            json!({"type":"message","message":{"role":"user","content":"typed label é"}}),
        );
        let done = append(
            &mut log,
            json!({"type":"done","outcome":"completed","error":null,"total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
        );
        let mut cache = Cache::default();
        let row = row_cached(&mut cache, "id".into(), path.clone()).unwrap();
        assert!(row.complete && row.done);
        assert_eq!(row.label.as_deref(), Some("typed label é"));
        assert!(row.header_read_bytes <= 524_289 && row.read_bytes <= 2_097_152);
        let before = cache.read;
        crate::session::list::checked(&path, done);
        assert_eq!(
            std::fs::read(path.join(SEEN)).unwrap(),
            done.to_string().as_bytes()
        );
        let observed = crate::session::physical::measured::Observer::new(&path);
        let row = row_cached(&mut cache, "id".into(), path).unwrap();
        assert!(!row.done);
        assert_eq!(
            (row.header_read_bytes, row.read_bytes, cache.read - before),
            (0, 0, 0)
        );
        assert_eq!(row.seen_read_bytes, done.to_string().len() as u64);
        assert_eq!(observed.counts().markers, row.seen_read_bytes);
        assert_eq!(observed.counts().journal, 0);
    }
    #[test]
    fn cold_long_suffix_probes_make_bounded_progress_without_default_settings() {
        let dir = lh_testkit::tempdir();
        let path = dir.path().to_owned();
        let directory = Directory::open(&path).unwrap();
        let mut log = directory.file(LOG, Open::New).unwrap();
        append(
            &mut log,
            json!({"type":"session","version":crate::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":1}),
        );
        append(
            &mut log,
            json!({"type":"settings","name":null,"profile":"far-before-tail","effort":null,"shell":null}),
        );
        append(
            &mut log,
            json!({"type":"frame","endpoint":"http://127.0.0.1:1/model", "wire":"chat_completions",
            "model":"fixture","instructions":"", "tools":[{"name":"giant","description":"x".repeat(9*1024*1024)}],
            "effort":null,"max_tokens":null,"extra_body":null,"cache_ttl":null}),
        );
        let mut cache = Cache::default();
        let mut previous = u64::MAX;
        for step in 0..4 {
            let row = row_cached(&mut cache, "id".into(), path.clone()).unwrap();
            assert!(!row.complete && !row.settings_known && row.settings.is_none());
            assert!(!row.label_known, "unknown is not an empty typed label");
            assert!(row.read_bytes <= 2_097_152 && row.header_read_bytes <= 524_289);
            if step > 0 {
                assert_eq!(row.header_read_bytes, 0);
            }
            let Cached::Ready(facts) = &cache.entries[&path] else {
                panic!("header reads")
            };
            assert!(
                facts.reverse < previous,
                "the next probe continues, not rescans"
            );
            previous = facts.reverse;
        }
    }
    #[test]
    fn stable_header_failures_are_cached_and_stamp_changes_invalidate_them() {
        let dir = lh_testkit::tempdir();
        let path = dir.path().to_owned();
        let directory = Directory::open(&path).unwrap();
        directory
            .file(LOG, Open::New)
            .unwrap()
            .write_all(b"not a header\n")
            .unwrap();
        let mut cache = Cache::default();
        assert!(row_cached(&mut cache, "id".into(), path.clone()).is_err());
        let before = cache.read;
        assert!(before > 0);
        assert!(row_cached(&mut cache, "id".into(), path.clone()).is_err());
        assert_eq!(cache.read, before);
        let mut log = directory.file(LOG, Open::Write).unwrap();
        log.set_len(0).unwrap();
        append(
            &mut log,
            json!({"type":"session","version":crate::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":2}),
        );
        let row = row_cached(&mut cache, "id".into(), path).unwrap();
        assert_eq!(row.created_ms, 2);
        assert!(cache.read > before);
    }

    #[test]
    fn seen_reads_use_the_held_directory_and_count_exact_decimal_bytes() {
        let root = lh_testkit::tempdir();
        let path = root.path().join("session");
        let dir = Directory::create(&path).unwrap();
        let text = u64::MAX.to_string();
        file::replace_with(&dir, SEEN, &[text.as_bytes()]).unwrap();
        std::fs::rename(&path, root.path().join("moved")).unwrap();
        let replacement = Directory::create(&path).unwrap();
        file::replace_with(&replacement, SEEN, &[b"7"]).unwrap();
        let observed = crate::session::physical::measured::Observer::new(root.path());
        assert_eq!(seen(&dir), (Some(u64::MAX), text.len() as u64));
        assert_eq!(observed.counts().markers, text.len() as u64);
        assert_eq!(observed.counts().journal, 0);
    }

    #[test]
    fn fifo_and_symlink_seen_markers_are_refused_without_reading_or_blocking() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::symlink},
        };

        let root = lh_testkit::tempdir();
        let path = root.path();
        let dir = Directory::open(path).unwrap();
        let mut log = dir.file(LOG, Open::New).unwrap();
        append(
            &mut log,
            json!({"type":"session","version":crate::session::VERSION,
            "shell":["/bin/sh","-c"],"created_ms":0}),
        );
        append(
            &mut log,
            json!({"type":"settings","name":"fixture",
            "profile":"fixture","effort":null,"shell":null}),
        );
        append(
            &mut log,
            json!({"type":"done","outcome":"completed","error":null,"total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
        );
        let original = std::fs::read(path.join(LOG)).unwrap();
        let marker = path.join(SEEN);
        let name = CString::new(marker.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated name in this test's private directory;
        // mkfifo writes no memory and no process opens a FIFO writer.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let observed = crate::session::physical::measured::Observer::new(path);
        assert_eq!(seen(&dir), (None, 0));
        assert!(File::open(&marker).is_err());
        let mut cache = Cache::default();
        let row = row_cached(&mut cache, "id".into(), path.to_owned()).unwrap();
        assert!(row.done && row.complete);
        assert_eq!(row.seen_read_bytes, 0);
        assert!(crate::session::list::unchecked(path));
        dir.remove(SEEN).unwrap();
        symlink(LOG, &marker).unwrap();
        assert_eq!(seen(&dir), (None, 0));
        assert!(File::open(&marker).is_err());
        assert!(crate::session::list::unchecked(path));
        assert_eq!(observed.counts().markers, 0);
        assert_eq!(std::fs::read(path.join(LOG)).unwrap(), original);
    }
}
