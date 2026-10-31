//! The lines a running turn writes for a reader that joins it. A turn's
//! durable record is written once, when it ends; until then its reply exists
//! only as these lines. One file per run, named for the daemon that wrote it,
//! because run numbers restart at one per process: a file left by an earlier
//! daemon is never read as this run's.
//!
//! Every line carries `at`, the log length when it was written, so a reader
//! orders these lines and the log's records as one stream. The file only
//! grows: a reply the turn drops is a `dropping` line, never a rewrite, so a
//! reader never reads a line twice or misses one. Streamed text is coalesced
//! into one line per [`COALESCE`], and each model step streams at most
//! [`STEP_BYTES`] of it. Nothing here is fsynced and nothing here is the
//! record: a line that fails to land costs a display, never a turn.
use crate::clock::Clock;
use crate::file::{self, Directory, Open};
use lh_core::error::{Error, Result};
use lh_core::json;
use lh_core::live::{Chunk, Kind, Level, Phase};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

/// Streamed text waits this long for more before it is written, so a reply
/// of many small chunks is one line per window, not one per token.
pub const COALESCE: Duration = Duration::from_millis(30);
/// The streamed text one model step writes; past it the step's text stops
/// and one note says so. The next step starts again.
pub const STEP_BYTES: usize = 8 * 1024 * 1024;
/// Coalesced text past this many bytes is written at once.
const PENDING_BYTES: usize = 64 * 1024;
/// One line is a streamed chunk, far smaller than a log record.
const LINE: usize = 1024 * 1024;
/// The lines one read returns, so a reader that fell behind stays responsive.
pub const BATCH: usize = 256;
/// How far back a sweep looks for a file's last whole line.
const TAIL: u64 = 4 * 1024;
/// How many finished files a session keeps.
const KEPT: usize = 4;
/// What the writer tells after each line it writes: the views of the run
/// read the file then.
pub type Wake = Arc<dyn Fn() + Send + Sync>;
/// What a step whose text passed [`STEP_BYTES`] says, once.
pub const CAPPED: &str = "the reply is too long to show while it is written";

/// One line of a live file: its payload and where it belongs in the stream.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Line {
    pub run: u64,
    /// The index of the turn's `started` record, so a reader names the turn
    /// without reading the log.
    pub turn: u64,
    /// The log length when the line was written.
    pub at: u64,
    #[serde(flatten)]
    pub kind: Kind,
}

/// Writes one run's live file. Held by the turn's sink for as long as it
/// runs; a thread of its own writes coalesced text whose window passed.
pub struct Live {
    name: String,
    shared: Arc<Shared>,
    flusher: Option<JoinHandle<()>>,
}
struct Shared {
    writer: Mutex<Writer>,
    due: Condvar,
}
struct Writer {
    file: File,
    run: u64,
    turn: u64,
    bytes: u64,
    /// The `at` of the next line, so `at` never goes backwards.
    at: u64,
    /// Told after each line lands.
    wake: Option<Wake>,
    /// Streamed text not written yet, and when it must be.
    pending: Option<(Chunk, String, Option<u64>, Instant)>,
    /// The text this model step streamed, and whether it passed the cap.
    step: usize,
    capped: bool,
    broken: bool,
    closed: bool,
}
impl Live {
    /// Creates this run's file, cutting any older file of that name: run
    /// numbers restart per process, so the name can be one an earlier daemon
    /// used.
    pub fn create(
        dir: &Directory,
        incarnation: &str,
        run: u64,
        wake: Option<Wake>,
    ) -> Result<Self> {
        let name = lh_core::live::file_name(incarnation, run);
        let file = dir.file(&name, Open::Either)?;
        file.set_len(0)?;
        crate::file::sync(&file)?;
        let shared = Arc::new(Shared {
            writer: Mutex::new(Writer {
                file,
                run,
                turn: 0,
                bytes: 0,
                at: 0,
                wake,
                pending: None,
                step: 0,
                capped: false,
                broken: false,
                closed: false,
            }),
            due: Condvar::new(),
        });
        let flushing = Arc::clone(&shared);
        let flusher = std::thread::Builder::new()
            .name("live-flush".into())
            .spawn(move || flushing.flush_when_due())?;
        Ok(Self {
            name,
            shared,
            flusher: Some(flusher),
        })
    }
    fn writer(&self) -> MutexGuard<'_, Writer> {
        self.shared.writer()
    }
    /// Names the turn these lines belong to: the index of its `started`
    /// record, which a turn writes before it says anything else.
    pub fn turn(&mut self, turn: u64) {
        self.writer().turn = turn;
    }
    /// The name a reader opens in the session directory.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The bytes written so far, coalesced text included.
    pub fn bytes(&self) -> u64 {
        let mut writer = self.writer();
        writer.flush();
        writer.bytes
    }
    /// The log length the next line is written at.
    pub fn at(&self) -> u64 {
        self.writer().at
    }
    /// Sets the log length the lines from here carry: the length when they
    /// are written. A turn sets it after every record it appends, so a line
    /// never claims to stand before a record the log already holds; text
    /// streamed before the record is written first, at the length before it.
    pub fn mark(&mut self, at: u64) {
        let mut writer = self.writer();
        writer.flush();
        writer.at = writer.at.max(at);
    }
    /// Writes one line at the marked length. Streamed text waits up to
    /// [`COALESCE`] for more of its kind; any other line writes it first. A
    /// request starts a model step, and its text cap again.
    pub fn append(&mut self, kind: Kind) {
        let mut writer = self.writer();
        if writer.broken {
            return;
        }
        let Kind::Delta {
            kind: chunk,
            content,
            elapsed_ms,
        } = kind
        else {
            writer.flush();
            if matches!(
                kind,
                Kind::State {
                    name: Phase::Requested
                }
            ) {
                writer.step = 0;
                writer.capped = false;
            }
            writer.write(kind);
            return;
        };
        if writer.capped {
            return;
        }
        writer.step = writer.step.saturating_add(content.len());
        if writer.step > STEP_BYTES {
            writer.flush();
            writer.capped = true;
            writer.write(Kind::Note {
                content: CAPPED.into(),
                level: Level::Warning,
            });
            return;
        }
        match &mut writer.pending {
            Some((pending, text, elapsed, _)) if *pending == chunk => {
                text.push_str(&content);
                if elapsed_ms.is_some() {
                    *elapsed = elapsed_ms;
                }
            }
            _ => {
                writer.flush();
                writer.pending = Some((
                    chunk,
                    content,
                    elapsed_ms,
                    Clock::default().now() + COALESCE,
                ));
                self.shared.due.notify_one();
            }
        }
        if writer
            .pending
            .as_ref()
            .is_some_and(|(_, text, ..)| text.len() >= PENDING_BYTES)
        {
            writer.flush();
        }
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        {
            let mut writer = self.writer();
            writer.flush();
            writer.closed = true;
        }
        self.shared.due.notify_one();
        if let Some(flusher) = self.flusher.take() {
            let _ = flusher.join();
        }
    }
}
impl Shared {
    fn writer(&self) -> MutexGuard<'_, Writer> {
        self.writer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
    /// Writes coalesced text once its window passed, until the turn lets go.
    fn flush_when_due(&self) {
        let mut writer = self.writer();
        while !writer.closed {
            let due = writer.pending.as_ref().map(|(.., due)| *due);
            writer = match due {
                None => self
                    .due
                    .wait(writer)
                    .unwrap_or_else(|error| error.into_inner()),
                Some(due) => match due.checked_duration_since(Clock::default().now()) {
                    None => {
                        writer.flush();
                        writer
                    }
                    Some(wait) => {
                        (self.due.wait_timeout(writer, wait))
                            .unwrap_or_else(|error| error.into_inner())
                            .0
                    }
                },
            };
        }
    }
}
impl Writer {
    /// Writes the coalesced text, if any.
    fn flush(&mut self) {
        if let Some((kind, content, elapsed_ms, _)) = self.pending.take() {
            self.write(Kind::Delta {
                kind,
                content,
                elapsed_ms,
            });
        }
    }
    fn write(&mut self, kind: Kind) {
        if self.broken {
            return;
        }
        let line = Line {
            run: self.run,
            turn: self.turn,
            at: self.at,
            kind,
        };
        let mut bytes = match json::encode(&line, LINE) {
            Ok(bytes) => bytes,
            // A chunk this large is a bug in the caller, not a turn's failure.
            Err(_) => return,
        };
        bytes.push(b'\n');
        let text = line.kind.is_delta();
        if self.file.write_all(&bytes).is_err() {
            // A line half written would be read as the next one's start: the
            // file goes back to its last whole line. Streamed text is what
            // made it large, so the step's text stops there, as at the cap,
            // and the smaller lines that close the turn still land; a file
            // that takes no line at all stops.
            let whole = self.file.set_len(self.bytes).is_ok()
                && self.file.seek(SeekFrom::Start(self.bytes)).is_ok();
            self.broken = !whole || !text || self.capped;
            if !self.broken {
                self.capped = true;
                self.write(Kind::Note {
                    content: CAPPED.into(),
                    level: Level::Warning,
                });
            }
            return;
        }
        self.bytes += bytes.len() as u64;
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

/// How far one reader has read a live file.
pub struct Reader {
    file: File,
    offset: u64,
}
impl Reader {
    /// Opens the live file `name`, if this session still has one.
    pub fn open(dir: &Directory, name: &str) -> Result<Option<Self>> {
        let Some(file) = file::missing(dir.file(name, Open::Read))? else {
            return Ok(None);
        };
        Ok(Some(Self { file, offset: 0 }))
    }
    /// Goes on from `offset`, a line end an earlier reader of this file
    /// took lines through.
    pub fn skip(&mut self, offset: u64) {
        self.offset = offset;
    }
    /// The offset this reader has read to.
    pub fn offset(&self) -> u64 {
        self.offset
    }
    /// The whole lines written since the last read, each with the offset it
    /// ends at, at most [`BATCH`] of them. A line still being written waits
    /// for the next read. The file only grows, so what was read stays read.
    pub fn read(&mut self) -> Result<Vec<(u64, Line)>> {
        let len = self.file.metadata()?.len();
        if len < self.offset {
            return Err(Error::new("SessionChanged"));
        }
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new((&self.file).take(len - self.offset));
        let mut lines = Vec::new();
        while lines.len() < BATCH {
            let line = file::line(&mut reader, LINE + 1)?;
            if line.len() > LINE {
                return Err(Error::new("RecordLimit"));
            }
            if line.last() != Some(&b'\n') {
                break;
            }
            self.offset += line.len() as u64;
            lines.push((self.offset, json::parse(&line)?));
        }
        Ok(lines)
    }
}
/// Deletes the live files no turn will finish: every one whose last whole
/// line is not `turn_end`, and every finished one but the newest `KEPT`.
///
/// Only the session's writer calls this, under its lock, so no file here is
/// still being written. A file that cannot be read or removed stays: a
/// display is never worth failing a session over.
pub fn sweep(dir: &Directory) {
    let Ok(names) = dir.entries() else {
        return;
    };
    let mut finished = Vec::new();
    for name in names
        .iter()
        .filter(|name| lh_core::live::is_file_name(name))
    {
        match ended(dir, name) {
            Some(modified) => finished.push((modified, name.clone())),
            None => {
                let _ = dir.remove(name);
            }
        }
    }
    finished.sort();
    for (_, name) in finished.into_iter().rev().skip(KEPT) {
        let _ = dir.remove(&name);
    }
}

/// When a file's last whole line is `turn_end`: its modification time, which
/// orders the files a session keeps. `None` when the turn did not close it,
/// or it is being written and has no whole line yet.
fn ended(dir: &Directory, name: &str) -> Option<SystemTime> {
    let mut file = dir.file(name, Open::Read).ok()?;
    let meta = file.metadata().ok()?;
    let (len, modified) = (meta.len(), meta.modified().ok()?);
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    if !tail.ends_with(b"\n") {
        return None;
    }
    let end = tail.len() - 1;
    let begin = (tail[..end].iter().rposition(|&b| b == b'\n')).map_or(0, |at| at + 1);
    match json::parse::<Line>(&tail[begin..=end]) {
        Ok(line) if line.kind.ends() => Some(modified),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::live::Disposition;
    use lh_core::record::Failure;
    use lh_testkit::{TempDir, tempdir};

    fn open() -> (TempDir, Directory) {
        let tmp = tempdir();
        let dir = Directory::create(&tmp.path().join("session")).unwrap();
        (tmp, dir)
    }
    fn delta(content: &str) -> Kind {
        Kind::Delta {
            kind: Chunk::Text,
            content: content.into(),
            elapsed_ms: None,
        }
    }
    fn end(at: u64) -> Kind {
        Kind::TurnEnd {
            disposition: Disposition::Done,
            done_at: Some(at),
        }
    }
    /// Every line a fresh reader finds in `name`.
    fn lines(dir: &Directory, name: &str) -> Vec<Line> {
        let mut reader = Reader::open(dir, name).unwrap().unwrap();
        let mut all = Vec::new();
        loop {
            let batch = reader.read().unwrap();
            if batch.is_empty() {
                return all;
            }
            all.extend(batch.into_iter().map(|(_, line)| line));
        }
    }
    fn text(lines: &[Line]) -> Vec<&str> {
        (lines.iter())
            .filter_map(|line| match &line.kind {
                Kind::Delta { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_line_still_being_written_is_not_returned() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        live.append(delta("one"));
        let written = live.bytes();
        let name = live.name().to_owned();
        let mut reader = Reader::open(&dir, &name).unwrap().unwrap();
        assert_eq!(reader.read().unwrap().len(), 1);
        // A daemon killed mid-write leaves a line without its newline.
        let mut file = dir.file(&name, Open::Write).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"{\"run\":1,\"turn\":0,\"at\":0,\"type\":")
            .unwrap();
        assert!(reader.read().unwrap().is_empty());
        assert_eq!(reader.offset(), written);
    }

    #[test]
    fn a_second_create_cuts_the_file_and_two_runs_never_share_one() {
        let (_tmp, dir) = open();
        let mut first = Live::create(&dir, "a1", 1, None).unwrap();
        first.turn(7);
        first.append(delta("gone"));
        first.bytes();
        let mut second = Live::create(&dir, "a1", 2, None).unwrap();
        second.turn(7);
        second.mark(5);
        second.append(delta("kept"));
        second.bytes();
        assert_ne!(first.name(), second.name());
        let kept = lines(&dir, second.name());
        assert_eq!(kept.len(), 1, "an older file of the same name is cut");
        assert!(matches!(&kept[0].kind, Kind::Delta { content, .. } if content == "kept"));
        assert_eq!((kept[0].run, kept[0].turn, kept[0].at), (2, 7, 5));
        // A restarted daemon reuses run numbers: the name is what tells them
        // apart, and it carries the daemon.
        let mut third = Live::create(&dir, "b2", 1, None).unwrap();
        third.mark(9);
        third.append(delta("next"));
        third.bytes();
        assert_eq!(lines(&dir, second.name()).len(), 1);
        assert_eq!(lines(&dir, third.name()).len(), 1);
    }

    #[test]
    fn at_never_goes_backwards_and_text_lands_before_the_record_after_it() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        live.mark(40);
        live.append(delta("one"));
        // A record appended after the text: the text keeps the length it
        // was streamed at, so a reader shows it before the record.
        live.mark(50);
        live.append(delta("two"));
        // A length read before a write cannot reorder the file.
        live.mark(12);
        assert_eq!(live.at(), 50);
        let read = lines(&dir, live.name());
        assert_eq!((read.len(), read[0].at, read[1].at), (2, 40, 50));
    }

    #[test]
    fn many_small_chunks_coalesce_into_one_line_per_window_without_a_cap_note() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        let began = Instant::now();
        for _ in 0..20_000 {
            live.append(delta("t"));
        }
        live.append(end(1));
        let elapsed = began.elapsed();
        let read = lines(&dir, live.name());
        let text = text(&read);
        let windows = (elapsed.as_millis() / COALESCE.as_millis()) as usize;
        assert!(
            text.len() <= windows + 2,
            "{} lines in {elapsed:?}: at most one per window",
            text.len()
        );
        assert_eq!(text.concat().len(), 20_000, "no chunk is lost");
        assert!(
            !read
                .iter()
                .any(|line| matches!(line.kind, Kind::Note { .. })),
            "coalesced text is far from any cap"
        );
        assert!(read.last().unwrap().kind.ends());
    }

    #[test]
    fn text_that_waits_is_written_when_its_window_passes() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        live.append(delta("alone"));
        // Nothing else is appended: the writer's own thread lands it.
        assert!(lh_testkit::until(
            || text(&lines(&dir, live.name())) == ["alone"]
        ));
    }

    #[test]
    fn a_step_past_its_text_cap_stops_says_so_once_and_the_next_step_streams_again() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        let chunk = "x".repeat(PENDING_BYTES);
        for _ in 0..STEP_BYTES / PENDING_BYTES {
            live.append(delta(&chunk));
        }
        live.append(delta("dropped"));
        live.append(delta("dropped too"));
        live.append(Kind::State {
            name: Phase::Requested,
        });
        live.append(delta("next step"));
        live.mark(4);
        live.append(end(3));
        let read = lines(&dir, live.name());
        let notes: Vec<_> = (read.iter())
            .filter_map(|line| match &line.kind {
                Kind::Note { content, level } => Some((content.as_str(), *level)),
                _ => None,
            })
            .collect();
        assert_eq!(notes, [(CAPPED, Level::Warning)], "one note per step");
        let text = text(&read);
        assert!(!text.iter().any(|text| text.contains("dropped")));
        assert_eq!(text.last(), Some(&"next step"), "the cap is per step");
        let last = read.last().unwrap();
        assert!(last.kind.ends(), "the turn still closes here");
        assert_eq!(last.at, 4);
    }

    #[test]
    fn a_dropped_reply_is_a_line_and_nothing_written_is_rewritten() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        live.append(Kind::State {
            name: Phase::Requested,
        });
        live.append(delta("gone"));
        let streamed = live.bytes();
        let mut reader = Reader::open(&dir, live.name()).unwrap().unwrap();
        assert_eq!(reader.read().unwrap().len(), 2);
        live.append(Kind::State {
            name: Phase::Dropping,
        });
        live.append(delta("kept"));
        assert!(live.bytes() > streamed, "the file only grows");
        let after: Vec<_> = (reader.read().unwrap().into_iter())
            .map(|(_, line)| line.kind)
            .collect();
        assert!(matches!(
            after.as_slice(),
            [Kind::State { name: Phase::Dropping }, Kind::Delta { content, .. }] if content == "kept"
        ));
    }

    #[test]
    fn a_compaction_line_carries_the_numbers_the_state_line_cannot() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1, None).unwrap();
        live.append(Kind::Compacted {
            removed: 3,
            failure: Failure::default(),
        });
        live.append(Kind::Compacted {
            removed: 0,
            failure: Failure {
                error: Some("LogFailed".into()),
                detail: Some("the log refused the edit".into()),
                at: Some("src/session.rs:1:1".into()),
            },
        });
        let lines = lines(&dir, live.name());
        assert!(
            matches!(&lines[0].kind, Kind::Compacted { removed: 3, failure }
            if failure.error.is_none())
        );
        assert!(
            matches!(&lines[1].kind, Kind::Compacted { removed: 0, failure }
            if failure.error.as_deref() == Some("LogFailed"))
        );
    }

    #[test]
    fn a_sweep_keeps_finished_files_and_drops_the_rest() {
        let (_tmp, dir) = open();
        for run in 1..=5 {
            let mut live = Live::create(&dir, "a1", run, None).unwrap();
            live.append(delta("x"));
            live.mark(2);
            live.append(end(1));
        }
        // A turn that died, and a file cut before its turn ended.
        let mut dead = Live::create(&dir, "c3", 9, None).unwrap();
        dead.append(delta("half"));
        dead.bytes();
        let torn = Live::create(&dir, "c3", 10, None).unwrap();
        dir.file(torn.name(), Open::Write)
            .unwrap()
            .write_all(b"{\"run\":10")
            .unwrap();
        // A file that is not a live file is never touched.
        dir.file("damaged-1.jsonl", Open::Either).unwrap();
        sweep(&dir);
        let left = dir.entries().unwrap();
        let mut live: Vec<_> = (left.iter())
            .filter(|name| lh_core::live::is_file_name(name))
            .cloned()
            .collect();
        live.sort();
        assert_eq!(
            live,
            [
                "live-a1-2.jsonl",
                "live-a1-3.jsonl",
                "live-a1-4.jsonl",
                "live-a1-5.jsonl"
            ],
            "the newest four finished files stay, the unfinished ones go"
        );
        assert!(left.iter().any(|name| name == "damaged-1.jsonl"));
    }
}
