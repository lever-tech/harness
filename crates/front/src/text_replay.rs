//! One moved canonical assistant text and a bounded sparse parser index. This
//! is source scratch, not a second transcript: no rendered rows rest here.
//! Core still owns spacing between blocks, seam filtering, continuation pieces
//! and their window. Interior visits do not manufacture an end-of-message flush.
use crate::{
    line::{Origin, Row, Spacing, Style, safe_borrowed},
    markdown::{Blocks, Checkpoint as MarkdownCheckpoint},
};
use lh_core::{
    conversation::TEXT_LIMIT,
    error::{Error, Result},
    projection::{FRAGMENT_BYTES, Source},
};
#[cfg(test)]
use std::cell::Cell;
use std::{mem::size_of, ops::Range};

const CHECKPOINT_ROWS: usize = 256;
const CHECKPOINT_BYTES: usize = FRAGMENT_BYTES;
// A raw byte can produce at most one logical row, apart from the final line.
// Every added mark advances at least one of these two independent strides.
const MAX_CHECKPOINTS: usize = TEXT_LIMIT / CHECKPOINT_ROWS + TEXT_LIMIT / CHECKPOINT_BYTES + 3;

/// An owner-validated source identity. Equality does not replace checking that
/// its edit revision is still authoritative before adopting a staged page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) revision: [u64; 2],
    pub(crate) index: u64,
    pub(crate) source: Source,
}

/// One logical row. `gap` is Core's pending blank-before-text decision, not a
/// source row. Feed this through Core's ordinary text/block append path, with
/// its existing before/after filter and continuation::fragments; never insert
/// it directly as an uncharged piece or number a second source ordinal.
pub(crate) struct TextRow {
    pub(crate) row: Row,
    pub(crate) gap: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct TextState {
    row: u64,
    begun: bool,
    blank: bool,
}
#[derive(Clone, Copy, Debug)]
struct Checkpoint {
    offset: u32,
    markdown: MarkdownCheckpoint,
    state: TextState,
}

/// At most one of these belongs to a view's active canonical record. Moving
/// between records/reseeding invalidates it; dropping it frees source AND marks.
/// Do not Clone it, retain one per historical record, or exempt its allocations
/// from staging/decoder scratch and the existing metadata allowance.
pub(crate) struct TextReplay {
    key: Key,
    text: String,
    style: Style,
    /// Core's spacing immediately before the first indexed row. Only a page
    /// entering row zero restores this; interior rows continue the text block.
    pub(crate) entrance: Option<Spacing>,
    checkpoints: Vec<Checkpoint>,
    rows: u64,
    #[cfg(test)]
    counts: Cell<Counts>,
}
/// Reserve this much of the EXISTING metadata allowance during construction,
/// before the first callback can fill staging rows. Replace the reservation
/// with metadata_bytes() after construction; it is not an added allowance.
pub(crate) const METADATA_LIMIT: usize =
    size_of::<TextReplay>() + MAX_CHECKPOINTS * size_of::<Checkpoint>();

impl TextReplay {
    /// Index the existing parser once, optionally emitting that initial fold
    /// directly into a bounded staging Core. Text is MOVED out of the decoded
    /// record; checkpoint lookahead retains only raw ranges into this String.
    /// This is the complete text of one message, with no preceding live parser.
    pub(crate) fn new(
        key: Key,
        text: String,
        style: Style,
        entrance: Option<Spacing>,
        mut emit: impl FnMut(TextRow),
    ) -> Result<Self> {
        if text.len() > TEXT_LIMIT {
            return Err(Error::new("ProjectionLimit"));
        }
        if key.index == u64::MAX || key.source.start > key.source.end {
            return Err(changed());
        }
        // A decoder may have spare capacity larger than the lawful text. Keep
        // its allocation in the usual case; never reject a lawful length just
        // because its producer over-reserved. This conversion drops the spare.
        let text = if text.capacity() > TEXT_LIMIT {
            text.into_boxed_str().into_string()
        } else {
            text
        };
        let mut checkpoints = Vec::<Checkpoint>::new();
        let mut scan = Scan::default();
        while !scan.finished {
            if checkpoints.last().is_none_or(|last| {
                scan.offset - last.offset as usize >= CHECKPOINT_BYTES
                    || scan.state.row - last.state.row >= CHECKPOINT_ROWS as u64
            }) {
                if checkpoints.len() == MAX_CHECKPOINTS {
                    return Err(Error::new("ProjectionLimit"));
                }
                if checkpoints.len() == checkpoints.capacity() {
                    let capacity = (checkpoints.capacity().max(1) * 2).min(MAX_CHECKPOINTS);
                    checkpoints.reserve_exact(capacity - checkpoints.len());
                }
                checkpoints.push(Checkpoint {
                    offset: scan.offset as u32,
                    markdown: scan.blocks.checkpoint(&text, scan.previous.clone())?,
                    state: scan.state,
                });
            }
            scan.step(&text, style, key, &mut emit)?;
        }
        Ok(Self {
            key,
            text,
            style,
            entrance,
            checkpoints,
            rows: scan.state.row,
            #[cfg(test)]
            counts: Cell::new(Counts {
                indexes: 1,
                ..scan.counts
            }),
        })
    }
    #[cfg(test)]
    pub(crate) fn counts(&self) -> Counts {
        self.counts.get()
    }
    #[cfg(test)]
    pub(crate) fn allocation(&self) -> usize {
        self.text.as_ptr() as usize
    }
    pub(crate) fn key(&self) -> Key {
        self.key
    }
    /// Logical source ordinals, excluding Core's source-less spacing rows.
    pub(crate) fn rows(&self) -> u64 {
        self.rows
    }
    /// Source capacity, not length: charge to the reused decoded-source scratch.
    pub(crate) fn source_bytes(&self) -> usize {
        self.text.capacity()
    }
    /// Includes unused checkpoint slots. Add this to the existing metadata
    /// accounting before retaining/adopting the index; no extra 4 MiB allowance.
    pub(crate) fn metadata_bytes(&self) -> usize {
        size_of::<Self>() + self.checkpoints.capacity() * size_of::<Checkpoint>()
    }
    /// Release all checkpoint storage while returning the original owned text.
    /// Plain Drop releases both; an Option owner should take/drop it on reset,
    /// source/revision change, record transition and return-to-latest.
    pub(crate) fn into_source(self) -> String {
        self.text
    }
    /// Visit logical ordinals [start,end), restoring the nearest earlier mark.
    /// A rendered-byte seam inside row R needs R included here; Core then cuts
    /// that row using its ORIGINAL rendered UTF-8 byte offsets, not raw offsets.
    /// This has no row vector/window and no fake EOF at an interior boundary.
    pub(crate) fn visit(
        &self,
        key: Key,
        range: Range<u64>,
        mut emit: impl FnMut(TextRow),
    ) -> Result<()> {
        if key != self.key || range.start > range.end || range.end > self.rows {
            return Err(changed());
        }
        if range.is_empty() {
            return Ok(());
        }
        let after = self
            .checkpoints
            .partition_point(|mark| mark.state.row <= range.start);
        let mark = self
            .checkpoints
            .get(after.saturating_sub(1))
            .ok_or_else(changed)?;
        if mark.state.row > range.start || (mark.state.blank && !mark.state.begun) {
            return Err(changed());
        }
        let mut scan = Scan {
            blocks: Blocks::restore(&self.text, mark.markdown, mark.offset as usize)?,
            offset: mark.offset as usize,
            state: mark.state,
            #[cfg(test)]
            counts: Counts {
                restores: 1,
                ..Counts::default()
            },
            ..Scan::default()
        };
        #[cfg(test)]
        {
            scan.counts.restored_bytes = scan.blocks.retained_bytes();
        }
        while scan.state.row < range.end && !scan.finished {
            scan.step(&self.text, self.style, key, &mut |text| {
                if text.row.origin.is_some_and(|at| range.contains(&at.row)) {
                    emit(text);
                }
            })?;
        }
        #[cfg(test)]
        self.counts.set(self.counts.get().plus(scan.counts));
        if scan.state.row < range.end {
            return Err(changed());
        }
        Ok(())
    }
}
fn changed() -> Error {
    Error::new("ProjectionChanged")
}

#[derive(Default)]
struct Scan {
    blocks: Blocks,
    offset: usize,
    previous: Option<Range<usize>>,
    state: TextState,
    finished: bool,
    #[cfg(test)]
    counts: Counts,
}
impl Scan {
    fn step(
        &mut self,
        text: &str,
        style: Style,
        key: Key,
        emit: &mut impl FnMut(TextRow),
    ) -> Result<()> {
        if self.offset <= text.len() {
            let tail = text.get(self.offset..).ok_or_else(changed)?;
            let size = tail.find('\n').unwrap_or(tail.len());
            let raw = &tail[..size];
            let end = self.offset + size;
            let blank = safe_borrowed(raw).trim().is_empty() && !self.blocks.fenced();
            let rows = self.blocks.push(raw, style)?;
            self.previous = Some(self.offset..end);
            // len+1 means every real input line, including a final empty line,
            // was consumed. Only that state is allowed to flush the parser.
            self.offset = end + 1;
            #[cfg(test)]
            {
                self.counts.lines += 1;
                self.counts.bytes += size + usize::from(end < text.len());
            }
            self.emit(rows, key, emit)?;
            if blank {
                self.state.blank |= self.state.begun;
            }
        } else if !self.finished {
            let rows = self.blocks.flush();
            self.emit(rows, key, emit)?;
            self.state.begun = false;
            self.state.blank = false;
            self.finished = true;
        }
        Ok(())
    }
    fn emit(&mut self, rows: Vec<Row>, key: Key, emit: &mut impl FnMut(TextRow)) -> Result<()> {
        for mut row in rows {
            row.origin = Some(Origin {
                index: key.index,
                row: self.state.row,
                part: 0,
                source: key.source,
            });
            self.state.row = self.state.row.checked_add(1).ok_or_else(changed)?;
            let gap = std::mem::take(&mut self.state.blank);
            self.state.begun = true;
            emit(TextRow { row, gap });
        }
        Ok(())
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counts {
    pub(crate) indexes: usize,
    pub(crate) lines: usize,
    pub(crate) bytes: usize,
    pub(crate) restores: usize,
    pub(crate) restored_bytes: usize,
}
#[cfg(test)]
impl Counts {
    fn plus(self, other: Self) -> Self {
        Self {
            indexes: self.indexes + other.indexes,
            lines: self.lines + other.lines,
            bytes: self.bytes + other.bytes,
            restores: self.restores + other.restores,
            restored_bytes: self.restored_bytes + other.restored_bytes,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::line::{Link, RowKind};

    pub(crate) const MARKDOWN: &str = "首 **太**\n[文](u)\n标题\n===\n| 甲 | 乙 |\n|---|---|\n| 中 | 😀 |\n```rs\n原 **样**\n\n```\n尾\u{1}";

    fn key() -> Key {
        let source = Source {
            start: 37,
            end: 9000,
            slot: 2,
        };
        Key {
            revision: [7, 11],
            index: 7,
            source,
        }
    }
    fn origin(row: u64, part: u64) -> Option<Origin> {
        let source = key().source;
        Some(Origin {
            index: 7,
            row,
            part,
            source,
        })
    }
    fn literal(row: &Row, ordinal: u64) {
        assert_eq!(row.origin, origin(ordinal, 0));
    }
    fn replay(text: impl Into<String>, style: Style) -> TextReplay {
        TextReplay::new(key(), text.into(), style, None, |_| {}).unwrap()
    }
    /// Visits exactly row `ordinal`, which must be that literal row.
    fn one(replay: &TextReplay, ordinal: u64, mut check: impl FnMut(TextRow)) {
        let mut count = 0;
        let visited = replay.visit(key(), ordinal..ordinal + 1, |text| {
            literal(&text.row, ordinal);
            check(text);
            count += 1;
        });
        visited.unwrap();
        assert_eq!(count, 1);
    }
    /// The one continuation piece of row `ordinal` between `start` and `stop`.
    fn piece(replay: &TextReplay, ordinal: u64, start: Option<u64>, stop: Option<u64>) -> Row {
        let mut pieces = Vec::new();
        one(replay, ordinal, |text| {
            crate::continuation::fragments(text.row, 4 * 1024 * 1024, start, stop, |piece| {
                pieces.push(piece)
            });
        });
        assert_eq!(pieces.len(), 1);
        pieces.remove(0)
    }
    pub(crate) fn markdown_literal(row: &Row, which: u64) {
        let plain = |text: &str| (Style::Plain, text.to_string());
        let fence = || (Style::Secondary, "```".to_string());
        let (kind, line) = match which {
            0 => (
                RowKind::Paragraph,
                vec![plain("首 "), (Style::Bold, "太".into())],
            ),
            1 => {
                let link = Link {
                    start: 0,
                    end: 3,
                    href: "u".into(),
                    target: None,
                };
                assert_eq!(row.links, [link]);
                (
                    RowKind::Paragraph,
                    vec![plain("文"), (Style::Link, " (u)".into())],
                )
            }
            2 => (
                RowKind::Heading { level: 1 },
                vec![(Style::Accent, "标题".into())],
            ),
            3 | 4 => {
                let RowKind::Table { header, cells } = &row.kind else {
                    panic!("literal table")
                };
                assert_eq!(*header, which == 3);
                assert!(row.line.0.is_empty());
                assert_eq!(cells.len(), 2);
                let (style, left, right) = if which == 3 {
                    (Style::Bold, "甲", "乙")
                } else {
                    (Style::Plain, "中", "😀")
                };
                for (column, (cell, text)) in cells.iter().zip([left, right]).enumerate() {
                    let at = (cell.column, cell.offset, cell.total);
                    assert_eq!(at, (column, 0, text.len()));
                    assert_eq!(cell.line.0, [(style, text.into())]);
                    assert!(cell.links.is_empty());
                }
                return;
            }
            5 => (
                RowKind::FenceOpen { lang: 3..5 },
                vec![fence(), plain("rs")],
            ),
            6 => (RowKind::FenceBody, vec![plain("原 **样**")]),
            7 => (RowKind::FenceBody, vec![plain("")]),
            8 => (RowKind::FenceClose, vec![fence()]),
            9 => (RowKind::Paragraph, vec![plain("尾\\u{1}")]),
            _ => panic!("unknown literal row"),
        };
        assert_eq!(row.kind, kind);
        assert_eq!(row.line.0, line);
    }

    #[test]
    fn checkpoint_pages_keep_literal_utf8_styles_links_tables_setext_and_fences() {
        // Move the stride across pending paragraph/setext, table mode and
        // fence states. Expected rows below are literals, not a second parser.
        for prefix in [250, 251, 253, 254, 255] {
            let text = format!("{}{MARKDOWN}", "pad\n".repeat(prefix));
            let mut ordinal = 0;
            let replay = TextReplay::new(key(), text, Style::Plain, None, |text| {
                literal(&text.row, ordinal);
                assert!(!text.gap);
                if ordinal < prefix as u64 {
                    assert_eq!(text.row.line.0, [(Style::Plain, "pad".into())]);
                } else {
                    markdown_literal(&text.row, ordinal - prefix as u64);
                }
                ordinal += 1;
            })
            .unwrap();
            assert_eq!(ordinal, prefix as u64 + 10);
            assert!(replay.checkpoints.len() >= 2);
            for which in (0..10).rev() {
                one(&replay, prefix as u64 + which, |text| {
                    assert!(!text.gap);
                    markdown_literal(&text.row, which);
                });
            }
        }
    }

    #[test]
    fn interior_visits_use_real_lookahead_not_a_premature_eof_flush() {
        let headed = replay("before\n标题\n===\nafter", Style::Secondary);
        assert_eq!(headed.rows(), 3);
        one(&headed, 1, |text| markdown_literal(&text.row, 2));
        let gapped = replay("一\n二\n\n三", Style::Secondary);
        for (ordinal, (literal_text, gap)) in [("一", false), ("二", false), ("三", true)]
            .into_iter()
            .enumerate()
        {
            one(&gapped, ordinal as u64, |text| {
                assert_eq!(text.gap, gap);
                assert_eq!(text.row.line.0, [(Style::Secondary, literal_text.into())]);
            });
        }
    }

    #[test]
    fn sparse_marks_restore_a_pending_table_and_the_true_final_flush() {
        let source = format!(
            "{}lead\n| 甲 | 乙 |\n|---|---|\n| 中 | 😀 |",
            "pad\n".repeat(255)
        );
        let table = replay(source, Style::Plain);
        assert_eq!(table.rows(), 258);
        assert!(table.checkpoints.iter().any(|mark| mark.state.row == 256));
        for (ordinal, which) in [(256, 3), (257, 4)] {
            one(&table, ordinal, |text| markdown_literal(&text.row, which));
        }
        let tail = replay(format!("{}尾", "pad\n".repeat(256)), Style::Plain);
        assert_eq!(tail.rows(), 257);
        let end = tail.text.len() + 1;
        assert!(
            tail.checkpoints
                .iter()
                .any(|mark| mark.offset as usize == end)
        );
        one(&tail, 256, |text| {
            assert_eq!(text.row.line.0, [(Style::Plain, "尾".into())]);
        });
    }

    #[test]
    fn existing_continuations_keep_literal_rendered_byte_and_table_seams() {
        let replay = replay(MARKDOWN, Style::Plain);
        for (start, stop, text, from, to, style) in [
            (None, Some(4), "首 ", 0, 4, Style::Plain),
            (Some(4), None, "太", 4, 7, Style::Bold),
        ] {
            let piece = piece(&replay, 0, start, stop);
            assert_eq!(piece.line.0, [(style, text.into())]);
            let part = (piece.part.start, piece.part.end, piece.part.total);
            assert_eq!(part, (from, to, 7));
            assert_eq!(piece.origin, origin(0, from));
        }
        let linked = piece(&replay, 1, None, Some(3));
        assert_eq!(linked.text(), "文");
        let part = (linked.part.start, linked.part.end, linked.part.total);
        assert_eq!(part, (0, 3, 7));
        let link = Link {
            start: 0,
            end: 3,
            href: String::new(),
            target: Some(0),
        };
        assert_eq!(linked.links, [link]);
        for (start, stop, column, text, from, to) in [
            (None, Some(4), 0, "甲", 0, 4),
            (Some(4), None, 1, "乙", 4, 8),
        ] {
            let piece = piece(&replay, 3, start, stop);
            let RowKind::Table { header, cells } = &piece.kind else {
                panic!("table piece")
            };
            assert!(*header);
            assert_eq!(cells.len(), 1);
            let cell = (cells[0].column, cells[0].offset, cells[0].total);
            assert_eq!(cell, (column, 0, 3));
            assert_eq!(cells[0].line.0, [(Style::Bold, text.into())]);
            let part = (piece.part.start, piece.part.end, piece.part.total);
            assert_eq!(part, (from, to, 8));
            assert_eq!(piece.origin, origin(3, from));
        }
    }

    #[test]
    fn multiple_backwards_pages_do_not_restart_whole_source_processing() {
        const ROWS: usize = 4096;
        const PAGE: usize = 128;
        let line = |ordinal: usize| [(Style::Plain, format!("row {ordinal:04} 界😀"))];
        let mut source = String::new();
        for ordinal in 0..ROWS {
            source.push_str(&format!("row {ordinal:04} 界😀\n"));
        }
        let allocation = source.as_ptr();
        let capacity = source.capacity();
        let mut initial_rows = 0;
        let replay = TextReplay::new(key(), source, Style::Plain, None, |text| {
            literal(&text.row, initial_rows as u64);
            assert_eq!(text.row.line.0, line(initial_rows));
            initial_rows += 1;
        })
        .unwrap();
        assert_eq!(initial_rows, ROWS);
        assert_eq!(replay.rows(), ROWS as u64);
        assert_eq!(replay.text.as_ptr(), allocation);
        assert_eq!(replay.source_bytes(), capacity);
        let initial = replay.counts.get();
        for start in (0..ROWS).step_by(PAGE).rev() {
            let mut next = start;
            replay
                .visit(key(), start as u64..(start + PAGE) as u64, |text| {
                    literal(&text.row, next as u64);
                    assert!(!text.gap);
                    assert_eq!(text.row.line.0, line(next));
                    next += 1;
                })
                .unwrap();
            assert_eq!(next, start + PAGE);
        }
        let counts = replay.counts.get();
        let pages = ROWS / PAGE;
        let allowance = pages * (PAGE + CHECKPOINT_ROWS + 2);
        let row_bytes = "row 0000 界😀\n".len();
        assert_eq!(counts.restores, pages);
        assert_eq!(initial.lines, ROWS + 1);
        assert!(counts.lines - initial.lines <= allowance, "{counts:?}");
        assert!(
            counts.bytes - initial.bytes <= allowance * row_bytes,
            "{counts:?}"
        );
        assert!(counts.restored_bytes <= pages * row_bytes);
        let replays = counts.lines < pages * ROWS;
        assert!(replays, "a whole-record replay per page must fail");
        assert!(replay.checkpoints.len() <= MAX_CHECKPOINTS);
        assert!(replay.checkpoints.capacity() <= MAX_CHECKPOINTS);
        let marks = replay.checkpoints.capacity() * size_of::<Checkpoint>();
        assert_eq!(replay.metadata_bytes(), size_of::<TextReplay>() + marks);
        assert!(replay.metadata_bytes() <= METADATA_LIMIT);
        assert!(replay.metadata_bytes() < 4 * 1024 * 1024);
        let source = replay.into_source();
        assert_eq!(source.as_ptr(), allocation);
        assert!(source.starts_with("row 0000 界😀\n"));
        assert!(source.ends_with("row 4095 界😀\n"));
    }

    #[test]
    fn byte_stride_skips_a_long_invisible_prefix_with_equal_row_ordinals() {
        let replay = replay(
            format!("{}VISIBLE", " \n".repeat(CHECKPOINT_BYTES)),
            Style::Plain,
        );
        assert_eq!(replay.rows(), 1);
        assert!(replay.checkpoints.len() >= 3);
        let before = replay.counts.get();
        one(&replay, 0, |text| {
            assert!(!text.gap);
            assert_eq!(text.row.line.0, [(Style::Plain, "VISIBLE".into())]);
        });
        let after = replay.counts.get();
        assert_eq!(after.lines - before.lines, 1);
        assert_eq!(after.bytes - before.bytes, "VISIBLE".len());
        assert!(replay.checkpoints.capacity() <= MAX_CHECKPOINTS);
    }

    #[test]
    fn moved_source_capacity_identity_ranges_and_corrupt_marks_are_checked() {
        let mut source = String::with_capacity(TEXT_LIMIT + 1);
        source.push_str("é\nend");
        let mut replay = replay(source, Style::Plain);
        assert_eq!(replay.key(), key());
        assert!(replay.source_bytes() <= TEXT_LIMIT);
        let mut calls = 0;
        let slot = Source {
            slot: 3,
            ..key().source
        };
        for (stale, range) in [
            (
                Key {
                    revision: [8, 11],
                    ..key()
                },
                0..1,
            ),
            (Key { index: 8, ..key() }, 0..1),
            (
                Key {
                    source: slot,
                    ..key()
                },
                0..1,
            ),
            (key(), Range { start: 2, end: 1 }),
            (key(), 0..3),
        ] {
            assert!(replay.visit(stale, range, |_| calls += 1).is_err());
        }
        replay.checkpoints[0].offset = 1; // middle of é, not a raw line boundary
        assert!(replay.visit(key(), 0..1, |_| calls += 1).is_err());
        assert_eq!(calls, 0);
        assert_eq!(replay.into_source(), "é\nend");
        let new = |key, text| TextReplay::new(key, text, Style::Plain, None, |_| {});
        let refused = new(key(), "x".repeat(TEXT_LIMIT + 1)).err().unwrap();
        assert_eq!(refused.name(), "ProjectionLimit");
        assert!(
            new(
                Key {
                    index: u64::MAX,
                    ..key()
                },
                "x".into()
            )
            .is_err()
        );
    }
}
