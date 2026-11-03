//! The lines a running turn reports for the views that join it, held in this
//! runtime's memory: a turn's durable record is written once, when it ends;
//! until then its reply exists only here. Only the latest run's lines are
//! kept, and they go when the next run begins.
//!
//! Every line carries `at`, the log length when it was written, so a view
//! reads these lines and the log's records as one stream, through one call
//! to the runtime: [`Live::follow`]. The lines only grow while their run
//! goes on: a reply the turn drops is a `dropping` line, never a rewrite.
//! Each model step streams at most [`STEP_BYTES`] of text, and one run's
//! lines take at most [`STREAM_LIMIT`] of memory.
use lh_core::error::{Error, Result};
use lh_core::live::{Kind, Level, Phase};
use lh_core::lock;
use lh_core::projection::{Follow, Followed, Item, LivePosition};
use lh_engine::stream::STREAM_LIMIT;
use lh_host::session::follow::{self, Budget};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

/// The streamed text one model step keeps; past it the step's text stops
/// and one note says so. The next step starts again.
pub(crate) const STEP_BYTES: usize = 8 * 1024 * 1024;
/// What a step whose text passed [`STEP_BYTES`], or a run whose lines passed
/// [`STREAM_LIMIT`], says, once.
pub(crate) const CAPPED: &str = "the reply is too long to show while it is written";
/// What one line costs beyond its text, against the run's limit.
const LINE_COST: usize = 128;
/// Adjacent text a read joins into one item, so a reply of many small
/// chunks reaches a view as a few events, not one per token.
const JOIN_BYTES: usize = 64 * 1024;
/// Told after each line: the views of the run read then.
pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

/// One line: its payload and the log length it stands after.
#[derive(Clone, Debug)]
pub(crate) struct Line {
    pub(crate) at: u64,
    pub(crate) kind: Kind,
}

#[derive(Default)]
struct Lines {
    run: u64,
    /// The `at` of the next line, so `at` never goes backwards.
    at: u64,
    lines: Vec<Line>,
    /// Text plus [`LINE_COST`] per line, against [`STREAM_LIMIT`].
    bytes: usize,
    /// The text this model step streamed, and whether it passed the cap.
    step: usize,
    capped: bool,
    full: bool,
    /// The turn kept none of its reply: only views already on the run
    /// read on.
    discarded: bool,
}
impl Lines {
    /// The line at `index`, with the lines after it before `through` of the
    /// same kind of text at the same log length joined in, and the index
    /// after them.
    fn joined(&self, index: usize, through: usize) -> Option<(usize, Line)> {
        let mut line = self.lines.get(index).filter(|_| index < through)?.clone();
        let mut next = index + 1;
        while let (
            Kind::Delta {
                kind,
                content,
                elapsed_ms,
            },
            Some(Line {
                at,
                kind:
                    Kind::Delta {
                        kind: more,
                        content: text,
                        elapsed_ms: elapsed,
                    },
            }),
        ) = (&mut line.kind, self.lines.get(next))
        {
            if next >= through || at != &line.at || more != kind || content.len() >= JOIN_BYTES {
                break;
            }
            content.push_str(text);
            *elapsed_ms = elapsed.or(*elapsed_ms);
            next += 1;
        }
        Some((next, line))
    }
}

/// The encoded size a line adds to a reply, at most: escaped text and its
/// envelope.
fn cost(line: &Line) -> u64 {
    let text = match &line.kind {
        Kind::Delta { content, .. } | Kind::Note { content, .. } => content.as_str(),
        _ => "",
    };
    let escaped = text.bytes().map(|byte| match byte {
        b'"' | b'\\' => 2,
        0..0x20 => 6,
        _ => 1,
    });
    escaped.sum::<u64>() + LINE_COST as u64
}

/// This runtime's lines of a session's latest run: written by its turn,
/// read by its views. Cheap to clone; every clone is the same lines.
#[derive(Clone)]
pub(crate) struct Live {
    lines: Arc<Mutex<Lines>>,
    wake: Option<Wake>,
    /// [`STREAM_LIMIT`], but for tests.
    limit: usize,
}
impl Default for Live {
    fn default() -> Self {
        Self::new(None)
    }
}
impl Live {
    pub(crate) fn new(wake: Option<Wake>) -> Self {
        Self {
            lines: Arc::default(),
            wake,
            limit: STREAM_LIMIT,
        }
    }
    /// Starts run `run`'s lines at log length `at`: the last run's go.
    pub(crate) fn begin(&self, run: u64, at: u64) {
        *lock(&self.lines) = Lines {
            run,
            at,
            ..Lines::default()
        };
    }
    /// Sets the log length the lines from here carry. A turn sets it after
    /// every record it appends, so a line never claims to stand before a
    /// record the log already holds.
    pub(crate) fn mark(&self, at: u64) {
        let mut lines = lock(&self.lines);
        lines.at = lines.at.max(at);
    }
    /// Adds one line at the marked length. A request starts a model step,
    /// and its text cap again.
    pub(crate) fn append(&self, mut kind: Kind) {
        let capped = || Kind::Note {
            content: CAPPED.into(),
            level: Level::Warning,
        };
        {
            let mut lines = lock(&self.lines);
            if lines.full {
                return;
            }
            match &kind {
                Kind::Delta { .. } if lines.capped => return,
                Kind::Delta { content, .. } => {
                    lines.step = lines.step.saturating_add(content.len());
                    if lines.step > STEP_BYTES {
                        lines.capped = true;
                        kind = capped();
                    }
                }
                Kind::State {
                    name: Phase::Requested,
                } => (lines.step, lines.capped) = (0, false),
                _ => {}
            }
            let line = Line { at: lines.at, kind };
            lines.bytes = lines.bytes.saturating_add(cost(&line) as usize);
            let line = match lines.bytes > self.limit {
                true => {
                    lines.full = true;
                    Line {
                        at: line.at,
                        kind: capped(),
                    }
                }
                false => line,
            };
            lines.lines.push(line);
        }
        if let Some(wake) = &self.wake {
            wake();
        }
    }
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<Line> {
        lock(&self.lines).lines.clone()
    }
    /// The turn kept none of its reply: a view that joins later reads none
    /// of it, while one already following it reads on to its end.
    pub(crate) fn discard(&self) {
        let mut lines = lock(&self.lines);
        (lines.full, lines.discarded) = (true, true);
    }
    /// The joined line of run `run` at `index`, before `through`, with the
    /// index after it: what a view's evicted live prefix reads again.
    pub(crate) fn line(&self, run: u64, index: u64, through: u64) -> Option<(u64, Line)> {
        let lines = lock(&self.lines);
        let through = usize::try_from(through).ok()?;
        if lines.run != run || lines.discarded || through > lines.lines.len() {
            return None;
        }
        let (next, line) = lines.joined(usize::try_from(index).ok()?, through)?;
        Some((next as u64, line))
    }
    /// One bounded step of the session at `path` after `cursor`, through the
    /// log length `end` this runtime applied: each live line comes after the
    /// records up to the length it was written at. A line written before the
    /// cursor's log length is what the records read already hold. `offset`
    /// continues a record too large for one step.
    pub(crate) fn follow(
        &self,
        path: &Path,
        end: u64,
        cursor: Follow,
        offset: u64,
    ) -> Result<Followed> {
        if cursor.log > end {
            return Err(Error::new("SessionChanged"));
        }
        let mut out = Followed {
            items: Vec::new(),
            cursor,
            more: false,
            part: None,
        };
        if offset > 0 {
            out.part = Some(follow::part(path, cursor.log, offset, end)?);
            return Ok(out);
        }
        // The lines this step may take, copied out so that no lock spans the
        // log's I/O, and the first line it cannot take: the records after
        // that line's length wait for it.
        let (run, window, cut) = {
            let lines = lock(&self.lines);
            let mut window = Vec::new();
            let mut cut = None;
            let own = cursor.run == lines.run;
            if own || !(cursor.only || lines.discarded) {
                let len = lines.lines.len();
                let mut next = if own {
                    (cursor.live as usize).min(len)
                } else {
                    0
                };
                let mut copied = Budget::default();
                while let Some((after, line)) = lines.joined(next, len) {
                    if line.at > end {
                        break;
                    }
                    if !copied.take(cost(&line)) {
                        cut = Some(line.at);
                        break;
                    }
                    window.push((next, after, line));
                    next = after;
                }
            }
            (lines.run, window, cut)
        };
        let mut budget = Budget::default();
        let mut log = cursor.log;
        let mut read = |to: u64, out: &mut Followed, budget: &mut Budget| -> Result<bool> {
            let records = follow::records(path, log, to, budget)?;
            log = records.end;
            if records.large {
                out.part = Some(follow::part(path, log, 0, end)?);
            }
            let items = records.records.into_iter();
            out.items
                .extend(items.map(|(end, record)| Item::Record { end, record }));
            out.cursor.log = log;
            Ok(log == to)
        };
        for (start, after, line) in window {
            if line.at > out.cursor.log && !read(line.at, &mut out, &mut budget)? {
                out.more = true;
                return Ok(out);
            }
            if !budget.take(cost(&line)) {
                out.more = true;
                return Ok(out);
            }
            (out.cursor.run, out.cursor.live) = (run, after as u64);
            if line.at >= cursor.log {
                out.items.push(Item::Live {
                    at: line.at,
                    position: LivePosition {
                        run,
                        start: start as u64,
                        end: after as u64,
                    },
                    live: line.kind,
                });
            }
        }
        let stop = cut.unwrap_or(end).max(out.cursor.log);
        out.more = !read(stop, &mut out, &mut budget)? || cut.is_some();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::live::Chunk;
    use lh_core::record::{Record, Settings};
    use lh_host::session::follow::{CHUNK_BYTES, CHUNK_RECORDS};
    use std::io::Write;

    fn line(value: &impl serde::Serialize) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        bytes
    }
    fn settings(name: &str) -> Vec<u8> {
        line(&Record::Settings(Settings {
            name: Some(name.into()),
            profile: "fixture".into(),
            effort: None,
            environment: None,
        }))
    }
    /// A log of a header and `names`, and each record's end.
    fn log(path: &Path, names: impl IntoIterator<Item = String>) -> Vec<u64> {
        let header = serde_json::json!({"type":"session",
            "version": lh_host::session::VERSION,
            "environment":["/bin/sh","-c"], "created_ms":0});
        let mut bytes = line(&header);
        let mut ends = vec![bytes.len() as u64];
        for name in names {
            bytes.extend(settings(&name));
            ends.push(bytes.len() as u64);
        }
        let mut file = std::fs::File::create(path.join(lh_host::session::LOG)).unwrap();
        file.write_all(&bytes).unwrap();
        ends
    }
    fn delta(content: &str) -> Kind {
        Kind::Delta {
            kind: Chunk::Text,
            content: content.into(),
            elapsed_ms: None,
        }
    }
    fn note(content: &str) -> Kind {
        Kind::Note {
            content: content.into(),
            level: Level::Detail,
        }
    }
    /// What `item` shows: a record's name or a line's text.
    fn shown(item: &Item) -> String {
        match item {
            Item::Record {
                record: Record::Settings(settings),
                ..
            } => settings.name.clone().unwrap(),
            Item::Live {
                live: Kind::Note { content, .. } | Kind::Delta { content, .. },
                ..
            } => content.clone(),
            _ => panic!("unexpected item"),
        }
    }
    fn cursor(log: u64, run: u64) -> Follow {
        Follow {
            log,
            run,
            live: 0,
            only: true,
        }
    }

    #[test]
    fn lines_and_records_come_in_order_in_bounded_steps_a_cursor_resumes() {
        let tmp = lh_testkit::tempdir();
        let prefix = 2 * CHUNK_RECORDS + 1;
        let ends = log(
            tmp.path(),
            (0..prefix + CHUNK_RECORDS).map(|n| n.to_string()),
        );
        let (start, boundary, end) = (ends[0], ends[prefix], *ends.last().unwrap());
        let live = Live::default();
        live.begin(1, start);
        live.append(note("initial"));
        live.mark(boundary);
        live.append(note("live"));
        let mut at = cursor(start, 1);
        let mut shown_all = Vec::new();
        for step in 0..4 {
            let read = live.follow(tmp.path(), end, at, 0).unwrap();
            assert_eq!(read.more, step != 3);
            let expected = if step == 3 { 3 } else { CHUNK_RECORDS };
            assert_eq!(read.items.len(), expected);
            shown_all.extend(read.items.iter().map(shown));
            at = read.cursor;
        }
        let names = |range: std::ops::Range<usize>| range.map(|index| index.to_string());
        let expected: Vec<_> = std::iter::once("initial".into())
            .chain(names(0..prefix))
            .chain(std::iter::once("live".into()))
            .chain(names(prefix..prefix + CHUNK_RECORDS))
            .collect();
        assert_eq!(shown_all, expected);
        assert_eq!((at.log, at.live), (end, 2));
        assert!(
            live.follow(tmp.path(), end, at, 0)
                .unwrap()
                .items
                .is_empty()
        );
        // A cursor past the applied end no longer goes on from it.
        let ahead = live.follow(tmp.path(), end - 1, at, 0);
        assert_eq!(ahead.err().unwrap().name(), "SessionChanged");
    }

    #[test]
    fn lines_and_records_share_one_byte_allowance() {
        let tmp = lh_testkit::tempdir();
        let half = "r".repeat(CHUNK_BYTES as usize / 2);
        let ends = log(tmp.path(), [half.clone(), half, "tail".into()]);
        let live = Live::default();
        live.begin(1, ends[0]);
        live.append(note(&"a".repeat(600 * 1024)));
        live.mark(ends[2]);
        live.append(note(&"b".repeat(600 * 1024)));
        let mut at = cursor(ends[0], 1);
        let mut sizes = Vec::new();
        loop {
            let read = live.follow(tmp.path(), ends[3], at, 0).unwrap();
            let mut charged = 0;
            for item in &read.items {
                charged += match item {
                    Item::Record { end, .. } => end - at.log,
                    Item::Live { live, .. } => cost(&Line {
                        at: 0,
                        kind: live.clone(),
                    }),
                };
                if let Item::Record { end, .. } = item {
                    at.log = *end;
                }
            }
            assert!(charged <= CHUNK_BYTES);
            sizes.push(read.items.len());
            at = read.cursor;
            if !read.more {
                break;
            }
        }
        assert_eq!(sizes, [2, 3]);
        assert_eq!(at.log, ends[3]);
    }

    #[test]
    fn skipped_and_other_runs_lines_are_bounded_and_future_lines_wait() {
        let tmp = lh_testkit::tempdir();
        let ends = log(tmp.path(), ["seen".into(), "later".into()]);
        let (old, start, end) = (ends[0], ends[1], ends[2]);
        let live = Live::default();
        live.begin(1, old);
        for _ in 0..CHUNK_RECORDS + 44 {
            live.append(note("already covered"));
        }
        live.mark(end);
        live.append(note("future"));
        // A view of another run reads none of these lines.
        let other = live.follow(tmp.path(), end, cursor(start, 2), 0).unwrap();
        assert!(
            other
                .items
                .iter()
                .all(|item| matches!(item, Item::Record { .. }))
        );
        assert_eq!(other.cursor.live, 0);
        let mut at = cursor(start, 1);
        let first = live.follow(tmp.path(), start, at, 0).unwrap();
        assert!(first.items.is_empty() && first.more);
        assert_eq!(first.cursor.live, CHUNK_RECORDS as u64);
        at = first.cursor;
        let waiting = live.follow(tmp.path(), start, at, 0).unwrap();
        assert!(waiting.items.is_empty() && !waiting.more);
        at = waiting.cursor;
        assert_eq!((at.log, at.live), (start, CHUNK_RECORDS as u64 + 44));
        let covered = live.follow(tmp.path(), end, at, 0).unwrap();
        let items: Vec<_> = covered.items.iter().map(shown).collect();
        assert_eq!(items, ["later", "future"]);
        assert!(!covered.more);
        // A view that follows any run joins this one from its first line.
        let any = Follow {
            only: false,
            ..cursor(end, 0)
        };
        let skipped = live.follow(tmp.path(), end, any, 0).unwrap();
        assert!(skipped.items.is_empty() && skipped.more);
        let joined = live.follow(tmp.path(), end, skipped.cursor, 0).unwrap();
        assert_eq!(
            joined.items.iter().map(shown).collect::<Vec<_>>(),
            ["future"]
        );
        assert_eq!(joined.cursor.run, 1);
    }

    #[test]
    fn a_large_record_after_a_line_comes_alone_in_parts() {
        let tmp = lh_testkit::tempdir();
        let large = "x".repeat(CHUNK_BYTES as usize + 1);
        let ends = log(tmp.path(), [large.clone()]);
        let live = Live::default();
        live.begin(1, ends[0]);
        live.append(note("before"));
        let at = cursor(ends[0], 1);
        let first = live.follow(tmp.path(), ends[1], at, 0).unwrap();
        assert_eq!(
            first.items.iter().map(shown).collect::<Vec<_>>(),
            ["before"]
        );
        assert!(first.more && first.part.is_none());
        let second = live.follow(tmp.path(), ends[1], first.cursor, 0).unwrap();
        assert!(second.items.is_empty());
        assert_eq!(second.cursor, first.cursor);
        let part = second.part.unwrap();
        assert_eq!((part.offset, part.source.start), (0, ends[0]));
        let next = part.next.unwrap();
        let more = live
            .follow(tmp.path(), ends[1], first.cursor, next)
            .unwrap();
        assert_eq!(more.part.unwrap().offset, next);
    }

    #[test]
    fn text_joins_on_read_and_at_never_goes_backwards() {
        let live = Live::default();
        live.begin(1, 40);
        for _ in 0..3 {
            live.append(delta("t"));
        }
        live.append(Kind::Delta {
            kind: Chunk::Reasoning,
            content: "r".into(),
            elapsed_ms: Some(3),
        });
        live.mark(50);
        live.append(delta("after"));
        live.mark(12);
        live.append(delta("late"));
        let at: Vec<_> = live.lines().iter().map(|line| line.at).collect();
        assert_eq!(at, [40, 40, 40, 40, 50, 50]);
        let (next, joined) = live.line(1, 0, 6).unwrap();
        assert!(matches!(joined.kind, Kind::Delta { content, .. } if content == "ttt"));
        assert_eq!(next, 3);
        assert!(
            matches!(live.line(1, 3, 6).unwrap().0, 4),
            "kinds stay apart"
        );
        let (next, joined) = live.line(1, 4, 6).unwrap();
        assert!(matches!(joined.kind, Kind::Delta { content, .. } if content == "afterlate"));
        assert_eq!(next, 6);
        // A line is bounded by `through`, and only its run reads it.
        assert_eq!(live.line(1, 4, 5).unwrap().0, 5);
        assert!(live.line(2, 0, 6).is_none() && live.line(1, 0, 7).is_none());
        // Joining stops at its bound: a reply of many chunks is a few events.
        live.begin(2, 0);
        let chunk = "x".repeat(JOIN_BYTES / 2);
        for _ in 0..5 {
            live.append(delta(&chunk));
        }
        assert_eq!(live.line(2, 0, 5).unwrap().0, 2);
    }

    #[test]
    fn a_step_past_its_text_cap_stops_says_so_once_and_the_next_step_streams_again() {
        let live = Live::default();
        let chunk = "x".repeat(1024 * 1024);
        for _ in 0..STEP_BYTES / chunk.len() {
            live.append(delta(&chunk));
        }
        live.append(delta("dropped"));
        live.append(delta("dropped too"));
        live.append(Kind::State {
            name: Phase::Requested,
        });
        live.append(delta("next step"));
        let lines = live.lines();
        let notes = (lines.iter())
            .filter(|line| matches!(&line.kind, Kind::Note { content, level: Level::Warning } if content == CAPPED))
            .count();
        assert_eq!(notes, 1, "one note per step");
        let texts: Vec<_> = (lines.iter())
            .filter_map(|line| match &line.kind {
                Kind::Delta { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert!(!texts.iter().any(|text| text.contains("dropped")));
        assert_eq!(texts.last(), Some(&"next step"), "the cap is per step");
    }

    #[test]
    fn a_run_past_its_limit_says_so_once_and_a_discarded_run_shows_no_joiner() {
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = woken.clone();
        let mut live = Live::new(Some(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        })));
        live.limit = 4 * LINE_COST;
        for _ in 0..10 {
            live.append(Kind::State {
                name: Phase::Generating,
            });
        }
        let lines = live.lines();
        assert_eq!(lines.len(), 5);
        assert!(matches!(&lines[4].kind, Kind::Note { content, .. } if content == CAPPED));
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 5);
        // The next run starts with the whole limit again.
        let tmp = lh_testkit::tempdir();
        let end = log(tmp.path(), [])[0];
        live.begin(2, end);
        live.append(delta("kept"));
        assert_eq!(live.lines().len(), 1);
        live.discard();
        live.append(delta("after"));
        assert_eq!(live.lines().len(), 1, "a discarded run takes no more");
        assert!(live.line(2, 0, 1).is_none());
        // Its own view reads on to the end; a view joining later reads none.
        let own = live.follow(tmp.path(), end, cursor(end, 2), 0).unwrap();
        assert_eq!(own.items.iter().map(shown).collect::<Vec<_>>(), ["kept"]);
        let any = Follow {
            only: false,
            ..cursor(end, 0)
        };
        let joined = live.follow(tmp.path(), end, any, 0).unwrap();
        assert!(joined.items.is_empty());
    }
}
