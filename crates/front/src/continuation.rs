//! Width-independent, owned source slices. A giant row/cell is never the
//! exception to the window: replay deterministically recovers any byte seam.
use crate::line::{Cell, Line, Link, Part, Row, RowKind};

/// The payload quantum follows neither screen width nor the size of a JSON
/// transport fragment.
const QUANTUM: usize = 64 * 1024;
/// A piece holds at most this many spans and links, even for punctuation-dense
/// input.
const SPANS: usize = 128;

fn len(line: &Line) -> usize {
    line.0.iter().map(|(_, text)| text.len()).sum()
}

pub(crate) fn fragments(
    mut row: Row,
    budget: usize,
    start: Option<u64>,
    stop: Option<u64>,
    mut emit: impl FnMut(Row),
) {
    // A marker is visible source text, not kind metadata repeated on every
    // piece. Every list row is normalized the same way, whatever the budget.
    if let RowKind::List { marker, .. } = &mut row.kind
        && !marker.is_empty()
    {
        let mut marker = std::mem::take(marker);
        let prefix = marker.len() + 1;
        marker.push(' ');
        let mut line = Line::raw(crate::line::Style::Accent, marker);
        line.0.append(&mut row.line.0);
        row.line = line;
        for link in &mut row.links {
            link.start += prefix;
            link.end += prefix;
        }
    }
    if matches!(row.kind, RowKind::Table { .. }) {
        row.line = Line(Vec::new());
    }
    let total = match &row.kind {
        RowKind::Table { cells, .. } => cells.iter().map(|cell| len(&cell.line) as u64 + 1).sum(),
        _ => len(&row.line) as u64,
    };
    let start = start.unwrap_or(0).min(total);
    let stop = stop.unwrap_or(total).min(total);
    let metadata = row.line.0.len()
        + row.links.len()
        + match &row.kind {
            RowKind::Table { cells, .. } => cells
                .iter()
                .map(|cell| 1 + cell.line.0.len() + cell.links.len())
                .sum(),
            _ => 0,
        };
    row.part = Part {
        start: 0,
        end: total,
        total,
    };
    if start == 0 && stop == total && row.bytes() <= budget.min(QUANTUM) && metadata <= SPANS {
        emit(row);
        return;
    }
    // A destination is a source reference, not a giant URL copied into every
    // piece: both consumers resolve it through the owner seam.
    let refs = |links: &mut Vec<Link>| {
        for (ordinal, link) in links.iter_mut().enumerate() {
            link.target = Some(ordinal);
            link.href = String::new();
        }
    };
    let kind_bytes = match &row.kind {
        RowKind::List { marker, .. } => marker.len(),

        RowKind::Call { artifact, .. } => artifact.as_ref().map_or(0, String::len),
        _ => 0,
    };
    let quantum = budget.saturating_sub(kind_bytes).clamp(4, QUANTUM);
    match std::mem::replace(&mut row.kind, RowKind::Paragraph) {
        RowKind::Table { header, cells } => {
            // The raw table fallback duplicates every giant cell. The shared
            // grid reconstructs it from cells when only a slice is resident.
            row.line = Line(Vec::new());
            let mut base = 0;
            for (column, mut cell) in cells.into_iter().enumerate() {
                let size = len(&cell.line);
                if base + (size as u64) < start {
                    base += size as u64 + 1;
                    continue;
                }
                if base >= stop {
                    break;
                }
                refs(&mut cell.links);
                let end = (stop - base).min(size as u64) as usize;
                pieces(
                    cell.line,
                    cell.links,
                    quantum,
                    start.saturating_sub(base).min(size as u64) as usize,
                    end,
                    |offset, line, links| {
                        let end = offset + len(&line);
                        let mut piece = row.clone();
                        piece.part = Part {
                            start: base + offset as u64,
                            end: base
                                + end as u64
                                + u64::from(end == size && base + (size as u64) < stop),
                            total,
                        };
                        if let Some(at) = &mut piece.origin {
                            at.part = piece.part.start;
                        }
                        piece.kind = RowKind::Table {
                            header,
                            cells: vec![Cell {
                                column,
                                offset,
                                total: size,
                                line,
                                links,
                            }],
                        };
                        emit(piece);
                    },
                );
                base += size as u64 + 1;
            }
        }
        kind => {
            row.kind = kind;
            let line = std::mem::replace(&mut row.line, Line(Vec::new()));
            let mut links = std::mem::take(&mut row.links);
            refs(&mut links);
            pieces(
                line,
                links,
                quantum,
                start as usize,
                stop as usize,
                |offset, line, links| {
                    let mut piece = row.clone();
                    piece.part = Part {
                        start: offset as u64,
                        end: (offset + len(&line)) as u64,
                        total,
                    };
                    if let Some(at) = &mut piece.origin {
                        at.part = piece.part.start;
                    }
                    piece.line = line;
                    piece.links = links;
                    emit(piece);
                },
            );
        }
    }
}

fn pieces(
    line: Line,
    links: Vec<Link>,
    quantum: usize,
    begin: usize,
    stop: usize,
    mut emit: impl FnMut(usize, Line, Vec<Link>),
) {
    let mut held = Line(Vec::new());
    let mut start = begin;
    let mut at = 0;
    let send =
        |held: &mut Line, start: usize, at: usize, emit: &mut dyn FnMut(usize, Line, Vec<Link>)| {
            let links = links
                .iter()
                .filter_map(|link| {
                    let from = link.start.max(start);
                    let to = link.end.min(at);
                    (from < to).then(|| Link {
                        start: from - start,
                        end: to - start,
                        ..link.clone()
                    })
                })
                .collect();
            emit(start, std::mem::replace(held, Line(Vec::new())), links);
        };
    for (style, text) in line.0 {
        let mut from = begin.saturating_sub(at).min(text.len());
        at += from;
        while from < text.len() && at < stop {
            let mut take = (quantum - (at - start))
                .min(text.len() - from)
                .min(stop - at);
            while !text.is_char_boundary(from + take) {
                take -= 1;
            }
            if take == 0 || held.0.len() >= SPANS {
                send(&mut held, start, at, &mut emit);
                start = at;
                continue;
            }
            held.0.push((style, text[from..from + take].to_owned()));
            from += take;
            at += take;
            if at - start == quantum {
                send(&mut held, start, at, &mut emit);
                start = at;
            }
        }
        if at == stop {
            break;
        }
    }
    if at > start || (stop == 0 && begin == 0) {
        send(&mut held, start, at, &mut emit);
    }
}
