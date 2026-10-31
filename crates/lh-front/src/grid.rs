//! The grid projection: logical rows at a width. Nothing here is stored; the
//! transcript keeps its rows unwrapped, and the terminal wraps them here, one
//! frame at a time. A rule takes the frame's width, a table is boxed, and a
//! queued prompt that is too long ends in an ellipsis.
use crate::line::{Line, Row, RowKind, Style};
use crate::width::columns;

/// A table's box: the pipe down its sides and between its cells, the dash of
/// its rules, and the left, crossing and right characters of each rule.
pub const PIPE: char = '\u{2502}';
pub const DASH: char = '\u{2500}';
/// `┌ ┬ ┐`, the rule above the first row.
const TOP: (char, char, char) = ('\u{250c}', '\u{252c}', '\u{2510}');
/// `├ ┼ ┤`, a rule between two rows.
const MIDDLE: (char, char, char) = ('\u{251c}', '\u{253c}', '\u{2524}');
/// `└ ┴ ┘`, the rule under the last row.
const BOTTOM: (char, char, char) = ('\u{2514}', '\u{2534}', '\u{2518}');
/// The narrowest a table's column is squeezed to before its rows show as they
/// were written; a cell wider than its column wraps, so nothing is lost and
/// the box keeps its borders however narrow the screen is.
const CELL: usize = 1;

/// Rows at `width` columns: a rule takes the width, a run of table rows one
/// box, and every other row as many screen rows as its text needs.
pub fn rows(body: &[Row], width: usize) -> Vec<Line> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut at = 0;
    while at < body.len() {
        if let RowKind::Table { .. } = body[at].kind {
            let mut end = at + 1;
            while end < body.len() && matches!(body[end].kind, RowKind::Table { .. }) {
                end += 1;
            }
            out.extend(table(&body[at..end], width));
            at = end;
            continue;
        }
        out.extend(row(&body[at], width));
        at += 1;
    }
    out
}

/// The screen rows one logical row takes. "screen" is the terminal's, not the
/// page's: a page lays its own rows out.
pub fn row(row: &Row, width: usize) -> Vec<Line> {
    let width = width.max(1);
    match &row.kind {
        RowKind::Rule => vec![Line::raw(Style::Accent, DASH.to_string().repeat(width))],
        RowKind::Queued { .. } => vec![ellipsis(&row.line, width)],
        // The marker keeps its glyph in the accent, two columns a level.
        RowKind::List { depth, marker, .. } => {
            let mut line = Line(Vec::new());
            if *depth > 0 {
                line.0
                    .push((Style::Plain, "  ".repeat(usize::from(*depth))));
            }
            line.0.push((Style::Accent, marker.clone()));
            line.0.push((Style::Plain, " ".into()));
            line.0.extend(row.line.0.iter().cloned());
            line.wrap(width)
        }
        // A quote is indented two columns and set in the secondary colour.
        RowKind::Quote => {
            let mut line = Line(Vec::new());
            line.0.push((Style::Secondary, "  ".into()));
            line.0.extend(row.line.0.iter().cloned());
            line.wrap(width)
        }
        _ => row.line.wrap(width),
    }
}

/// `line` in `width` columns, ending in ` …` when it is longer: a queued
/// prompt says it goes on without wrapping.
fn ellipsis(line: &Line, width: usize) -> Line {
    if columns(&line.text()) <= width {
        return line.clone();
    }
    // The marker needs one cell of its own and a space before it: a line too
    // narrow for both is cut, never widened past the frame.
    if width <= 2 {
        return line.clone().clip(width);
    }
    let mut short = line.clone().clip(width - 2);
    short.0.push((Style::Secondary, " \u{2026}".into()));
    short
}

/// A table's rows as one box: each column as wide as its widest cell, the
/// header row bold, a rule setting every row apart from the next, and a row
/// shorter than the rows beside it padded. A cell wider than its column wraps
/// inside it, so no text is dropped. The table is squeezed to `width`
/// columns; one with more columns than `width` can hold shows as it was
/// written.
pub fn table(rows: &[Row], width: usize) -> Vec<Line> {
    let body: Vec<(&RowKind, &Row)> = (rows.iter())
        .filter_map(|row| match &row.kind {
            kind @ RowKind::Table { .. } => Some((kind, row)),
            _ => None,
        })
        .collect();
    let cells: Vec<&Vec<Line>> = (body.iter())
        .filter_map(|(kind, _)| match kind {
            RowKind::Table { cells, .. } => Some(cells),
            _ => None,
        })
        .collect();
    let count = cells.iter().map(|row| row.len()).max().unwrap_or(0);
    let mut widths = vec![0; count];
    for row in &cells {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(columns(&cell.text()));
        }
    }
    // The pipes at each end, and the ` | ` between the columns.
    let total = |widths: &[usize]| 4 + widths.iter().sum::<usize>() + 3 * count.saturating_sub(1);
    while total(&widths) > width && widths.iter().any(|width| *width > CELL) {
        let widest = widths
            .iter()
            .enumerate()
            .max_by_key(|(_, width)| **width)
            .map(|(index, _)| index)
            .unwrap_or(0);
        widths[widest] -= 1;
    }
    if total(&widths) > width {
        return (body.iter())
            .flat_map(|(_, row)| row.line.wrap(width))
            .collect();
    }
    if body.is_empty() {
        return Vec::new();
    }
    // The box closes on every side, so a table reads as one block even when a
    // row inside it wraps.
    let mut out = Vec::with_capacity(body.len() * 2 + 1);
    out.push(edge(&widths, TOP));
    for (index, row) in cells.iter().enumerate() {
        // Each cell's own rows, wrapped to its column: the tallest one sets
        // the row's height and the others are padded, so the pipes line up
        // through every row the cell takes.
        let folded: Vec<Vec<Line>> = (widths.iter().enumerate())
            .map(|(column, width)| match row.get(column) {
                Some(cell) => wrap_cell(cell, *width),
                None => vec![Line(Vec::new())],
            })
            .collect();
        let height = folded.iter().map(Vec::len).max().unwrap_or(1);
        for at in 0..height {
            let mut line = Line::raw(Style::Plain, format!("{PIPE} "));
            for (column, width) in widths.iter().enumerate() {
                if column > 0 {
                    line.0.push((Style::Plain, format!(" {PIPE} ")));
                }
                let held = folded[column].get(at);
                let shown = held.map(|cell| columns(&cell.text())).unwrap_or(0);
                if let Some(cell) = held {
                    line.0.extend(cell.0.iter().cloned());
                }
                if shown < *width {
                    line.0.push((Style::Plain, " ".repeat(width - shown)));
                }
            }
            line.0.push((Style::Plain, format!(" {PIPE}")));
            out.push(line);
        }
        // A row that wraps takes several rows of the screen, so the rule
        // after it is what tells its last row from the next row's first.
        let kind = if index + 1 < body.len() {
            MIDDLE
        } else {
            BOTTOM
        };
        out.push(edge(&widths, kind));
    }
    out
}

/// One rule of a table's box: each column as wide as it is, and `left`,
/// `cross` and `right` at its ends and between the columns, so the box's own
/// pipes line up through it.
fn edge(widths: &[usize], (left, cross, right): (char, char, char)) -> Line {
    let mut rule = String::new();
    rule.push(left);
    for (column, width) in widths.iter().enumerate() {
        if column > 0 {
            rule.push(cross);
        }
        rule.push_str(&DASH.to_string().repeat(width + 2));
    }
    rule.push(right);
    Line::raw(Style::Plain, rule)
}

/// The rows a cell takes in `width` columns: its own words, kept whole where
/// they fit, and cut where a word alone is wider than the column.
fn wrap_cell(cell: &Line, width: usize) -> Vec<Line> {
    cell.wrap(width.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::{Row, Spacing};

    fn row(id: u64, kind: RowKind, line: Line) -> Row {
        Row {
            id,
            kind,
            line,
            links: Vec::new(),
            space: Spacing::Text,
        }
    }
    fn texts(rows: &[Line]) -> Vec<String> {
        rows.iter().map(Line::text).collect()
    }
    fn cell(text: &str) -> Line {
        Line::raw(Style::Plain, text.into())
    }

    #[test]
    fn a_rule_takes_the_rows_width() {
        let rule = row(0, RowKind::Rule, Line::raw(Style::Accent, "".into()));
        assert_eq!(texts(&rows(&[rule], 12)), ["\u{2500}".repeat(12)]);
    }

    #[test]
    fn a_queued_row_that_does_not_fit_ends_in_an_ellipsis() {
        let waiting = row(
            0,
            RowKind::Queued { ordinal: None },
            Line::raw(Style::Accent, "\u{bb} a long queued prompt".into()),
        );
        let shown = texts(&rows(&[waiting], 12));
        assert_eq!(shown.len(), 1, "a queued row is one row");
        assert!(shown[0].ends_with(" \u{2026}"), "{shown:?}");
        assert_eq!(columns(&shown[0]), 12);
    }

    #[test]
    fn a_queued_row_too_narrow_for_an_ellipsis_is_only_cut() {
        let waiting = row(
            0,
            RowKind::Queued { ordinal: None },
            Line::raw(Style::Accent, "a long queued prompt".into()),
        );
        for width in 1..=2 {
            let shown = texts(&rows(std::slice::from_ref(&waiting), width));
            assert_eq!(shown.len(), 1);
            assert!(columns(&shown[0]) <= width, "{width}: {shown:?}");
            assert!(!shown[0].ends_with('\u{2026}'), "{width}: {shown:?}");
        }
    }

    #[test]
    fn a_table_is_one_box_with_a_rule_under_every_row() {
        let body = vec![
            row(
                0,
                RowKind::Table {
                    header: true,
                    cells: vec![cell("name"), cell("n")],
                },
                Line::raw(Style::Plain, "| name | n |".into()),
            ),
            row(
                1,
                RowKind::Table {
                    header: false,
                    cells: vec![cell("a"), cell("1")],
                },
                Line::raw(Style::Plain, "| a | 1 |".into()),
            ),
        ];
        let shown = texts(&rows(&body, 20));
        assert_eq!(
            shown,
            [
                "\u{250c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{252c}\u{2500}\u{2500}\u{2500}\u{2510}",
                "\u{2502} name \u{2502} n \u{2502}",
                "\u{251c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{253c}\u{2500}\u{2500}\u{2500}\u{2524}",
                "\u{2502} a    \u{2502} 1 \u{2502}",
                "\u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2534}\u{2500}\u{2500}\u{2500}\u{2518}",
            ]
        );
    }

    #[test]
    fn a_table_too_narrow_for_its_columns_shows_as_it_was_written() {
        let body = vec![row(
            0,
            RowKind::Table {
                header: false,
                cells: vec![cell("a"), cell("b"), cell("c"), cell("d")],
            },
            Line::raw(Style::Plain, "| a | b | c | d |".into()),
        )];
        assert_eq!(
            texts(&rows(&body, 8)).concat(),
            "| a | b| c | d|",
            "a row too narrow for its columns shows as it was written"
        );
    }

    #[test]
    fn a_table_keeps_its_borders_however_narrow_the_screen_is() {
        let body = vec![
            row(
                0,
                RowKind::Table {
                    header: true,
                    cells: vec![cell("name"), cell("state"), cell("note")],
                },
                Line::raw(Style::Plain, "| name | state | note |".into()),
            ),
            row(
                1,
                RowKind::Table {
                    header: false,
                    cells: vec![cell("parser"), cell("done"), cell("a long note that wraps")],
                },
                Line::raw(Style::Plain, "| parser | done | a long note |".into()),
            ),
        ];
        // Three columns need `4 + 3 + 6 = 13` cells for a box; below that the
        // rows show as they were written.
        for width in 13..=60 {
            let shown = texts(&rows(&body, width));
            assert!(
                shown.iter().all(|row| columns(row) <= width),
                "{width}: {shown:?}"
            );
            // Every row of the box is one width: the pipes line up through
            // the rows that wrap inside it.
            let wide = columns(&shown[0]);
            for row in &shown {
                assert_eq!(columns(row), wide, "{width}: a warped border: {shown:?}");
                if row.starts_with('\u{2502}') {
                    assert!(row.ends_with('\u{2502}'), "{width}: {row:?}");
                }
            }
            assert!(shown[0].starts_with('\u{250c}'), "{width}: {shown:?}");
            assert!(shown[1].starts_with('\u{2502}'), "{width}: {shown:?}");
            assert!(shown.len() > 4, "{width}: {shown:?}");
        }
        // A cell's words stay whole while its column can hold them, and its
        // text is all there however narrow it gets.
        let joined = texts(&rows(&body, 30)).join("\n");
        for word in ["parser", "done", "long", "note"] {
            assert!(joined.contains(word), "{word} at 30: {joined}");
        }
        // At a cell a column, the letters are all there, a row of each cell
        // at a time. Nothing is dropped for the box.
        let letters = |text: &str| -> String {
            let mut letters: Vec<char> = text.chars().filter(char::is_ascii_alphanumeric).collect();
            letters.sort_unstable();
            letters.into_iter().collect()
        };
        assert_eq!(
            letters(&texts(&rows(&body, 13)).join("")),
            letters("namestatenoteparserdonealongnotethatwraps")
        );
    }

    #[test]
    fn a_cell_wider_than_its_column_wraps_inside_it() {
        let long = cell("one two three");
        let body = vec![row(
            0,
            RowKind::Table {
                header: false,
                cells: vec![long, cell("x")],
            },
            Line::raw(Style::Plain, "| one two three | x |".into()),
        )];
        let shown = texts(&rows(&body, 20));
        let joined = shown.join("\n");
        for word in ["one", "two", "three"] {
            assert!(joined.contains(word), "{joined}");
        }
        assert!(shown.iter().all(|row| columns(row) <= 20), "{shown:?}");
    }
}
