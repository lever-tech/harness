//! The lines a running turn writes for a reader that joins it. A turn's
//! durable record is written once, when it ends; until then its reply exists
//! only as these lines. One file per run, named for the daemon that wrote it,
//! because run numbers restart at one per process: a file left by an earlier
//! daemon is never read as this run's.
//!
//! Every line carries `at`, the log length when it was written, so a reader
//! orders these lines and the log's records as one stream. Nothing here is
//! fsynced and nothing here is the record: a line that fails to land costs a
//! display, never a turn.
use super::Failure;
use crate::{
    error::{Error, Result},
    file::{self, Directory, Open},
    json,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
    time::SystemTime,
};

/// Past this many bytes, or `LIVE_LINES` lines, the file takes no more
/// streamed text: a long reply shows short instead of leaving a reader behind.
pub const LIVE_BYTES: u64 = 8 * 1024 * 1024;
pub const LIVE_LINES: usize = 8_192;
/// One line is a streamed chunk, far smaller than a log record.
const LINE: usize = 1024 * 1024;
/// The lines one read returns, so a reader that fell behind stays responsive.
const BATCH: usize = 256;
/// How far back a sweep looks for a file's last whole line.
const TAIL: u64 = 4 * 1024;
/// How many finished files a session keeps.
const KEPT: usize = 4;

/// What the turn reported before it said anything. It replaces the log's
/// `requested`, `generating`, `dropped`, `compacting` and `compacted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Requested,
    Generating,
    /// The text streamed so far is not kept; the reply starts over.
    Dropping,
    Compacting,
}

/// What a `delta` streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Chunk {
    Text,
    Reasoning,
}

/// How loudly a `note` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Warning,
    Detail,
}

/// How a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Done,
    Failed,
    Aborted,
}

/// One line's own payload. Every line also carries its run, turn and offset.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    State {
        name: Phase,
    },
    Delta {
        kind: Chunk,
        content: String,
        /// Since the attempt began, when this chunk arrived.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
    },
    Note {
        content: String,
        level: Level,
    },
    /// The end of a compaction, with the numbers a state line cannot carry.
    /// `failure` is nested, not flattened: it carries its own `at`, and one
    /// object may not hold two of them.
    Compacted {
        removed: usize,
        failure: Failure,
    },
    /// A call waiting for the user: `id` is what an answer names, `call` is
    /// the command, the MCP call, or the message to a child, as it is shown.
    Approval {
        id: u64,
        tool_call_id: String,
        call: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    /// Another view answered, or cancellation closed this question.
    Resolved {
        id: u64,
    },
    /// An accepted input was not sent. The text comes back for editing; it is
    /// not permission to send it again.
    Returned {
        sequence: u64,
        text: String,
    },
    /// The turn is over. `done_at` is the log length its `done` record ends
    /// at, and `None` when the turn wrote none.
    TurnEnd {
        disposition: Disposition,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_at: Option<u64>,
    },
}
impl Kind {
    fn is_delta(&self) -> bool {
        matches!(self, Self::Delta { .. })
    }
    /// Whether this line closes the turn.
    pub fn ends(&self) -> bool {
        matches!(self, Self::TurnEnd { .. })
    }
}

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

/// Writes one run's live file. Held by the turn's sink for as long as it runs.
pub struct Live {
    file: File,
    name: String,
    run: u64,
    turn: u64,
    bytes: u64,
    lines: usize,
    /// The `at` of the last line written, so `at` never goes backwards.
    at: u64,
    capped: bool,
    broken: bool,
}
impl Live {
    /// Creates this run's file, cutting any older file of that name: run
    /// numbers restart per process, so the name can be one an earlier daemon
    /// used.
    pub fn create(dir: &Directory, incarnation: &str, run: u64) -> Result<Self> {
        let name = format!("live-{incarnation}-{run}.jsonl");
        let file = dir.file(&name, Open::Either)?;
        file.set_len(0)?;
        file.sync_all()?;
        Ok(Self {
            file,
            name,
            run,
            turn: 0,
            bytes: 0,
            lines: 0,
            at: 0,
            capped: false,
            broken: false,
        })
    }
    /// Names the turn these lines belong to: the index of its `started`
    /// record, which a turn writes before it says anything else.
    pub fn turn(&mut self, turn: u64) {
        self.turn = turn;
    }
    /// The name a reader opens in the session directory.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The bytes written so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    /// The log length the last line was written at.
    pub fn at(&self) -> u64 {
        self.at
    }
    /// Sets the log length the lines from here carry: the length when they
    /// are written. A turn sets it after every record it appends, so a line
    /// never claims to stand before a record the log already holds.
    pub fn mark(&mut self, at: u64) {
        self.at = self.at.max(at);
    }
    /// Removes every streamed text line and keeps the rest, in order. A reply
    /// the turn did not keep is not the log's, so this file does not keep it
    /// either: what a reader already saw is not what it may still read. An
    /// approval or a note written after the text stays where it was.
    pub fn discard_text(&mut self) {
        if self.broken || self.bytes == 0 {
            return;
        }
        let (mut kept, mut bytes, mut lines) = (Vec::new(), 0u64, 0usize);
        let read = (|| -> Result<()> {
            self.file.seek(SeekFrom::Start(0))?;
            let mut reader = BufReader::new((&self.file).take(self.bytes));
            loop {
                let line = file::line(&mut reader, LINE + 1)?;
                if line.last() != Some(&b'\n') {
                    return Ok(());
                }
                if json::parse::<Line>(&line)?.kind.is_delta() {
                    continue;
                }
                bytes += line.len() as u64;
                lines += 1;
                kept.extend_from_slice(&line);
            }
        })();
        if read.is_err()
            || self.file.set_len(0).is_err()
            || self.file.seek(SeekFrom::Start(0)).is_err()
            || self.file.write_all(&kept).is_err()
        {
            self.broken = true;
            return;
        }
        self.bytes = bytes;
        self.lines = lines;
    }
    /// Writes one line at the marked length. Past the cap streamed text
    /// stops and one note says why; every other line still lands, so the
    /// turn still closes here.
    pub fn append(&mut self, kind: Kind) {
        if self.broken {
            return;
        }
        let at = self.at;
        if self.bytes < LIVE_BYTES && self.lines < LIVE_LINES {
            self.write(kind, at);
        } else if kind.is_delta() {
            if !self.capped {
                self.capped = true;
                self.write(
                    Kind::Note {
                        content: "the reply is too long to show while it is written".into(),
                        level: Level::Warning,
                    },
                    at,
                );
            }
        } else {
            self.write(kind, at);
        }
    }
    fn write(&mut self, kind: Kind, at: u64) {
        let line = Line {
            run: self.run,
            turn: self.turn,
            at,
            kind,
        };
        let mut bytes = match json::encode(&line, LINE) {
            Ok(bytes) => bytes,
            // A chunk this large is a bug in the caller, not a turn's failure.
            Err(_) => return,
        };
        bytes.push(b'\n');
        if self.file.write_all(&bytes).is_err() {
            // A file that cannot grow keeps what matters: streamed text is
            // what made it large, and a reader already has it. Dropping the
            // text frees the room the next line needs.
            self.discard_text();
            if self.broken || self.file.write_all(&bytes).is_err() {
                self.broken = true;
                let _ = self.file.set_len(self.bytes);
                let _ = self.file.seek(SeekFrom::Start(self.bytes));
                return;
            }
        }
        self.bytes += bytes.len() as u64;
        self.lines += 1;
        self.at = at;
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
    /// The offset this reader has read to.
    pub fn offset(&self) -> u64 {
        self.offset
    }
    /// The file was cut under this reader — the turn dropped the text it had
    /// streamed. Go on from the file's new end rather than reading it again:
    /// what was already shown stays shown.
    pub fn resync(&mut self) -> Result<()> {
        self.offset = self.file.metadata()?.len();
        Ok(())
    }
    /// The whole lines written since the last read, each with the offset it
    /// ends at, at most `BATCH` of them. A line still being written waits for
    /// the next read. A file the turn wrote again — it dropped the text it had
    /// streamed — starts at zero with the lines it kept, so a reader that
    /// finds it shorter, or a line that does not start at zero, reads it
    /// whole from there: what it already read no longer exists.
    pub fn read(&mut self) -> Result<Option<Vec<(u64, Line)>>> {
        let len = self.file.metadata()?.len();
        if len < self.offset {
            self.offset = 0;
        }
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new((&self.file).take(len - self.offset));
        let (mut lines, mut offset) = (Vec::new(), self.offset);
        loop {
            let line = file::line(&mut reader, LINE + 1)?;
            if line.len() > LINE {
                return Err(Error::new("RecordLimit"));
            }
            if line.last() != Some(&b'\n') {
                break;
            }
            let start = offset;
            offset += line.len() as u64;
            match json::parse(&line) {
                Ok(parsed) => lines.push((offset, parsed)),
                // Read from the middle of a line the file no longer holds.
                Err(_) if start > 0 => {
                    self.offset = 0;
                    return self.read();
                }
                Err(error) => return Err(error),
            }
            if lines.len() == BATCH {
                break;
            }
        }
        self.offset = offset;
        Ok(Some(lines))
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
    for name in names.iter().filter(|name| live_name(name)) {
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

/// `name` names a live file.
fn live_name(name: &str) -> bool {
    name.starts_with("live-") && name.ends_with(".jsonl")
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
    use crate::test_support::{TempDir, tempdir};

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
        while let Some(batch) = reader.read().unwrap() {
            if batch.is_empty() {
                break;
            }
            all.extend(batch.into_iter().map(|(_, line)| line));
        }
        all
    }

    #[test]
    fn a_line_still_being_written_is_not_returned() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1).unwrap();
        live.append(delta("one"));
        let name = live.name().to_owned();
        let mut reader = Reader::open(&dir, &name).unwrap().unwrap();
        assert_eq!(reader.read().unwrap().unwrap().len(), 1);
        // A daemon killed mid-write leaves a line without its newline.
        let mut file = dir.file(&name, Open::Write).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"{\"run\":1,\"turn\":0,\"at\":0,\"type\":")
            .unwrap();
        assert!(reader.read().unwrap().unwrap().is_empty());
        assert_eq!(reader.offset(), live.bytes());
        // The rest of the line still arrives, and the reader takes it.
        live.append(delta("two"));
        assert_eq!(lines(&dir, &name).len(), 2);
    }

    #[test]
    fn a_second_create_cuts_the_file_and_two_runs_never_share_one() {
        let (_tmp, dir) = open();
        let mut first = Live::create(&dir, "a1", 1).unwrap();
        first.turn(7);
        first.append(delta("gone"));
        let mut second = Live::create(&dir, "a1", 2).unwrap();
        second.turn(7);
        second.mark(5);
        second.append(delta("kept"));
        assert_ne!(first.name(), second.name());
        let kept = lines(&dir, second.name());
        assert_eq!(kept.len(), 1, "an older file of the same name is cut");
        assert!(matches!(&kept[0].kind, Kind::Delta { content, .. } if content == "kept"));
        assert_eq!((kept[0].run, kept[0].turn, kept[0].at), (2, 7, 5));
        // A restarted daemon reuses run numbers: the name is what tells them
        // apart, and it carries the daemon.
        let mut third = Live::create(&dir, "b2", 1).unwrap();
        third.mark(9);
        third.append(delta("next"));
        assert_eq!(lines(&dir, second.name()).len(), 1);
        assert_eq!(lines(&dir, third.name()).len(), 1);
    }

    #[test]
    fn at_never_goes_backwards() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1).unwrap();
        live.mark(40);
        live.append(delta("one"));
        // A length read before a write cannot reorder the file.
        live.mark(12);
        live.append(delta("two"));
        assert_eq!(live.at(), 40);
        assert_eq!(lines(&dir, live.name())[1].at, 40);
    }

    #[test]
    fn a_capped_file_stops_text_says_so_once_and_still_closes() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1).unwrap();
        for _ in 0..LIVE_LINES {
            live.append(delta("x"));
        }
        live.append(delta("dropped"));
        live.append(delta("dropped too"));
        live.mark(4);
        live.append(end(3));
        let lines = lines(&dir, live.name());
        assert_eq!(lines.len(), LIVE_LINES + 2);
        let notes: Vec<_> = (lines.iter())
            .filter_map(|line| match &line.kind {
                Kind::Note { content, level } => Some((content.as_str(), *level)),
                _ => None,
            })
            .collect();
        assert_eq!(notes.len(), 1, "one note, not one per dropped chunk");
        assert_eq!(notes[0].1, Level::Warning);
        assert!(notes[0].0.contains("too long"));
        let last = lines.last().unwrap();
        assert!(last.kind.ends(), "the turn still closes here");
        assert_eq!(last.at, 4);
        // Without text the file is small: the cap costs a reply, not a reader.
        assert!(live.bytes() < LIVE_BYTES);
    }

    #[test]
    fn a_dropped_reply_leaves_no_text_behind_and_keeps_what_came_after() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1).unwrap();
        live.append(Kind::State {
            name: Phase::Requested,
        });
        live.append(delta("gone"));
        live.append(Kind::Resolved { id: 7 });
        live.append(delta("also gone"));
        let streamed = live.bytes();
        live.discard_text();
        assert!(live.bytes() < streamed);
        live.append(delta("kept"));
        let read = lines(&dir, live.name());
        let kinds: Vec<_> = (read.iter()).map(|line| &line.kind).collect();
        assert_eq!(kinds.len(), 3);
        assert!(matches!(kinds[0], Kind::State { .. }));
        assert!(matches!(kinds[1], Kind::Resolved { id: 7 }));
        assert!(matches!(kinds[2], Kind::Delta { content, .. } if content == "kept"));
        // Nothing streamed, nothing to drop.
        live.discard_text();
        assert!(matches!(lines(&dir, live.name()).as_slice(),
            [_, _] if true));
    }

    #[test]
    fn a_compaction_line_carries_the_numbers_the_state_line_cannot() {
        let (_tmp, dir) = open();
        let mut live = Live::create(&dir, "a1", 1).unwrap();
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
            let mut live = Live::create(&dir, "a1", run).unwrap();
            live.append(delta("x"));
            live.mark(2);
            live.append(end(1));
        }
        // A turn that died, and a file cut before its turn ended.
        let mut dead = Live::create(&dir, "c3", 9).unwrap();
        dead.append(delta("half"));
        let torn = Live::create(&dir, "c3", 10).unwrap();
        dir.file(torn.name(), Open::Write)
            .unwrap()
            .write_all(b"{\"run\":10")
            .unwrap();
        // A file that is not a live file is never touched.
        dir.file("damaged-1.jsonl", Open::Either).unwrap();
        sweep(&dir);
        let left = dir.entries().unwrap();
        let mut live: Vec<_> = (left.iter())
            .filter(|name| live_name(name))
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
