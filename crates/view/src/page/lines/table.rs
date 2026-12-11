//! Lay each semantic cell out independently; wrapping a row of joined cells
//! would lose the columns and make continued text look like another record.
//! Only what stands between the cells is drawn, a `│` between columns and a
//! rule between rows: no frame stands around them, as a page's table has none.
use lh_front::{
    Line,
    line::{Row, RowKind, Style},
    source::Place,
    width::columns,
};

/// Beyond this much painted table, the cells read one row each instead.
const PAINT_MOST: usize = 1024 * 1024;

/// Return no table when there is no header, when the columns do not fit, or
/// when wrapping would multiply a small source into too many painted cells.
/// The budget is spent by counting a row's screen rows before any of them is
/// kept, so an over-budget row never materializes its wrapped cells.
pub(super) fn painted(rows: &[Row], width: usize, next: &mut u32) -> Option<Vec<Line>> {
    painted_with_budget(rows, width, PAINT_MOST, next)
}

fn painted_with_budget(
    rows: &[Row],
    width: usize,
    budget: usize,
    next: &mut u32,
) -> Option<Vec<Line>> {
    let RowKind::Table { header: true, .. } = &rows.first()?.kind else {
        return None;
    };

    // A ragged row may carry more cells than the header; take the longest row's
    // count, so a cell never falls outside the table and no table is given up for it.
    let mut wanted: Vec<usize> = Vec::new();
    for row in rows {
        let RowKind::Table { cells, .. } = &row.kind else {
            return None;
        };
        if wanted.len() < cells.len() {
            // Two columns of a cell and the one that tells it from its
            // neighbour, and no frame beside them.
            if cells.len() > width.saturating_add(1) / 3 {
                return None;
            }
            wanted.resize(cells.len(), 2);
        }
        for (need, cell) in wanted.iter_mut().zip(cells) {
            *need = (*need).max(columns(&cell.line.text()));
        }
    }

    let count = wanted.len();
    if count == 0 {
        return None;
    }
    // How many columns the table holds: every cell of it is placed in that
    // same width, so a copy rebuilds the table the drag came from.
    let held = u32::try_from(count).unwrap_or(u32::MAX);

    let pad = usize::from(count.saturating_mul(5).saturating_sub(1) <= width);
    // What stands between the cells: a pad either side of each, and the `│`
    // that tells a column from its neighbour. The two columns a frame would
    // stand in are the cells'.
    let between = count * (1 + 2 * pad) - 1;
    let body_room = width - between;
    let widths = shares(&wanted, body_room);
    let across = widths.iter().sum::<usize>() + between;
    let mut remaining = budget;
    let mut lines: Vec<Line> = Vec::new();

    for (index, row) in rows.iter().enumerate() {
        let RowKind::Table { cells, header } = &row.kind else {
            unreachable!("rows checked above");
        };
        let row_index = u32::try_from(index).unwrap_or(u32::MAX);
        // Each cell keeps one name, shared by every screen row it wraps
        // into, so a copy reads it once and in column order.
        let placed: Vec<Line> = cells
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(col, (cell, _))| {
                let place = Place::Cell {
                    row: row_index,
                    col: u32::try_from(col).unwrap_or(u32::MAX),
                    columns: held,
                    header: *header,
                };

                super::format::cell_line(cell.clone(), place, next)
            })
            .collect();
        // A rule stands between two rows and around none of them: the last
        // row of a table closes on nothing.
        let closes = usize::from(index + 1 < rows.len());
        // The height is counted in the geometry the wrapping below uses, and a
        // row past the budget leaves before any of its cells is wrapped.
        let mut tall = 1;
        for (cell, width) in placed.iter().zip(&widths) {
            tall = tall.max(cell.rows(*width));
            if tall.saturating_add(closes).saturating_mul(across) > remaining {
                return None;
            }
        }
        let painted = tall.saturating_add(closes).checked_mul(across)?;
        remaining = remaining.checked_sub(painted)?;

        let wrapped: Vec<_> = placed
            .iter()
            .zip(&widths)
            .map(|(cell, width)| super::format::wrap(cell, *width))
            .collect();

        for line in 0..tall {
            let mut row = Line::default();
            for (col, width) in widths.iter().enumerate() {
                let content = wrapped.get(col).and_then(|lines| lines.get(line));
                let used = content.map_or(0, |line| columns(&line.text()));

                if col != 0 {
                    row = row.and(Style::Chrome, "│".into());
                }
                if pad != 0 {
                    row = row.and(Style::Chrome, " ".into());
                }
                if let Some(content) = content {
                    row.spans.extend(content.spans.iter().cloned());
                }
                row = row.and(Style::Chrome, " ".repeat(width.saturating_sub(used) + pad));
            }
            lines.push(row);
        }

        if closes != 0 {
            lines.push(rule(&widths, pad));
        }
    }

    Some(lines)
}

fn shares(wanted: &[usize], room: usize) -> Vec<usize> {
    let mut widths = vec![2; wanted.len()];
    let mut left = room - 2 * wanted.len();

    while left != 0 {
        let before = left;
        for (width, need) in widths.iter_mut().zip(wanted) {
            if *width < *need {
                *width += 1;
                left -= 1;
                if left == 0 {
                    break;
                }
            }
        }
        if left == before {
            break;
        }
    }

    widths
}

/// The rule between two rows: a run of `─` the width of each column, joined
/// where the columns meet. It ends where the cells end, with no edge of its own.
fn rule(widths: &[usize], pad: usize) -> Line {
    let mut line = String::new();
    for (index, width) in widths.iter().enumerate() {
        if index != 0 {
            line.push('┼');
        }
        line.extend(std::iter::repeat_n('─', width + 2 * pad));
    }
    Line::new(Style::Chrome, &line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_front::line::Cell;

    /// A table of these rows, the first of them the header.
    fn table(rows: &[&[&str]]) -> Vec<Row> {
        rows.iter()
            .enumerate()
            .map(|(index, cells)| {
                let cells = cells
                    .iter()
                    .map(|text| Cell {
                        line: Line::new(Style::Text, text),
                        links: Vec::new(),
                        source: None,
                    })
                    .collect();
                let kind = RowKind::Table {
                    header: index == 0,
                    cells,
                };
                Row::new(kind, Line::default())
            })
            .collect()
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    /// The characters a frame would draw: none of them is a table's.
    const FRAME: [char; 8] = ['┌', '┐', '└', '┘', '├', '┤', '┬', '┴'];

    #[test]
    fn wrapped_cells_remain_in_their_columns_and_the_rules_stand_between_them() {
        let table = "| A | B |\n| --- | --- |\n| one two three | x y |";
        let rows = super::super::format::markdown(table, 15, &mut 0);
        let text = rows.iter().map(Line::text).collect::<Vec<_>>();

        assert_eq!(
            text,
            [
                " A       │ B   ",
                "─────────┼─────",
                " one two │ x y ",
                " three   │     ",
            ]
        );
        assert!(text.iter().all(|line| columns(line) == 15));
    }

    /// A table is told by what stands between its cells: a `│` between two
    /// columns and a rule between two rows, and nothing along its edges.
    #[test]
    fn a_table_has_no_frame_around_it() {
        let rows = table(&[&["A", "B"], &["one", "two"], &["three", "four"]]);
        let text = texts(&painted(&rows, 24, &mut 0).expect("a table that fits"));

        assert_eq!(
            text,
            [
                " A     │ B    ",
                "───────┼──────",
                " one   │ two  ",
                "───────┼──────",
                " three │ four ",
            ]
        );
        for line in &text {
            assert!(!line.contains(FRAME), "{line:?}");
            assert!(!line.starts_with('│') && !line.ends_with('│'), "{line:?}");
        }
        // The last row closes on nothing, as a page's last row does.
        assert!(!text.last().unwrap().contains(['─', '┼']));
    }

    #[test]
    fn the_budget_counts_the_rule_between_two_rows_and_none_around_them() {
        let rows = table(&[&["x"], &["x"]]);

        assert!(painted_with_budget(&rows, 10, 12, &mut 0).is_some());
        assert!(painted_with_budget(&rows, 10, 11, &mut 0).is_none());
    }

    #[test]
    fn the_budget_is_the_painted_cells_and_a_row_is_counted_before_it_is_kept() {
        let rows = table(&[&["A"], &["one two three"]]);
        let lines =
            painted_with_budget(&rows, 10, 40, &mut 0).expect("a table that fits its budget");
        let text = texts(&lines);

        assert_eq!(
            text,
            [" A        ", "──────────", " one two  ", " three    "]
        );
        assert_eq!(lines.len() * 10, 40);
        assert!(painted_with_budget(&rows, 10, 39, &mut 0).is_none());
    }

    #[test]
    fn a_row_taller_than_the_paint_budget_shows_no_table() {
        let tall = "x".repeat(1_000_000);
        let rows = table(&[&["A"], &[tall.as_str()]]);

        assert!(painted(&rows, 10, &mut 0).is_none());
    }

    #[test]
    fn a_row_longer_than_the_header_keeps_its_cells_in_columns() {
        let rows = table(&[&["A"], &["xx", "yy"]]);
        let text = texts(&painted(&rows, 11, &mut 0).expect("a longer row still paints"));

        assert_eq!(text, [" A  │    ", "────┼────", " xx │ yy "]);
    }

    #[test]
    fn when_columns_do_not_fit_the_cells_still_read_in_order() {
        let rows = super::super::format::markdown("| A | B |\n| - | - |\n| xx | yy |", 4, &mut 0);
        let text = texts(&rows).join("\n");

        assert!(!text.contains(['─', '┼']), "{text}");
        assert!(text.find("xx").unwrap() < text.find("yy").unwrap());
    }
}
