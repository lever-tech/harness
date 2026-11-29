//! Lay each semantic cell out independently; wrapping a row of joined cells
//! would lose the columns and make continued text look like another record.
use lh_front::{
    Line,
    line::{Row, RowKind, Style},
    source::Place,
    width::columns,
};

/// Beyond this much box material, show the cells without padding instead.
const PAINT_MOST: usize = 1024 * 1024;

/// Return no box when there is no header, when the columns do not fit, or
/// when wrapping would multiply a small source into too many painted cells.
/// The budget is spent by counting a row's screen rows before any of them is
/// kept, so an over-budget row never materializes its wrapped cells.
pub(super) fn boxed(rows: &[Row], width: usize, next: &mut u32) -> Option<Vec<Line>> {
    boxed_with_budget(rows, width, PAINT_MOST, next)
}

fn boxed_with_budget(
    rows: &[Row],
    width: usize,
    budget: usize,
    next: &mut u32,
) -> Option<Vec<Line>> {
    let RowKind::Table { header: true, .. } = &rows.first()?.kind else {
        return None;
    };

    // A ragged row may carry more cells than the header; take the longest row's
    // count, so a cell never falls outside the box and no box is given up for it.
    let mut wanted: Vec<usize> = Vec::new();
    for row in rows {
        let RowKind::Table { cells, .. } = &row.kind else {
            return None;
        };
        if wanted.len() < cells.len() {
            if cells.len() > width.saturating_sub(1) / 3 {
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

    let pad = usize::from(count.saturating_mul(5).saturating_add(1) <= width);
    let body_room = width - (count * (1 + 2 * pad) + 1);
    let widths = shares(&wanted, body_room);
    let across = widths.iter().sum::<usize>() + count * (1 + 2 * pad) + 1;
    let mut remaining = budget.checked_sub(across)?;
    let mut lines = vec![rule(&widths, pad, ['┌', '┬', '┐'])];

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
        // The height is counted in the geometry the wrapping below uses, and a
        // row past the budget leaves before any of its cells is wrapped.
        let mut tall = 1;
        for (cell, width) in placed.iter().zip(&widths) {
            tall = tall.max(cell.rows(*width));
            if tall.saturating_add(1).saturating_mul(across) > remaining {
                return None;
            }
        }
        let painted = tall.saturating_add(1).checked_mul(across)?;
        remaining = remaining.checked_sub(painted)?;

        let wrapped: Vec<_> = placed
            .iter()
            .zip(&widths)
            .map(|(cell, width)| super::format::wrap(cell, *width))
            .collect();

        for line in 0..tall {
            let mut row = Line::new(Style::Chrome, "│");
            for (col, width) in widths.iter().enumerate() {
                let content = wrapped.get(col).and_then(|lines| lines.get(line));
                let used = content.map_or(0, |line| columns(&line.text()));

                if pad != 0 {
                    row = row.and(Style::Chrome, " ".into());
                }
                if let Some(content) = content {
                    row.spans.extend(content.spans.iter().cloned());
                }
                row = row.and(
                    Style::Chrome,
                    format!("{}│", " ".repeat(width.saturating_sub(used) + pad)),
                );
            }
            lines.push(row);
        }

        let edges = if index + 1 == rows.len() {
            ['└', '┴', '┘']
        } else {
            ['├', '┼', '┤']
        };
        lines.push(rule(&widths, pad, edges));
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

fn rule(widths: &[usize], pad: usize, edges: [char; 3]) -> Line {
    let [left, joint, right] = edges;
    let mut line = String::from(left);
    for (index, width) in widths.iter().enumerate() {
        if index != 0 {
            line.push(joint);
        }
        line.extend(std::iter::repeat_n('─', width + 2 * pad));
    }
    line.push(right);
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

    #[test]
    fn wrapped_cells_remain_in_their_columns_and_the_box_closes() {
        let table = "| A | B |\n| --- | --- |\n| one two three | x y |";
        let rows = super::super::format::markdown(table, 15, &mut 0);
        let text = rows.iter().map(Line::text).collect::<Vec<_>>();

        assert_eq!(text.first().unwrap(), "┌───────┬─────┐");
        assert!(text.iter().any(|line| line == "│ one   │ x y │"));
        assert!(text.iter().any(|line| line == "│ three │     │"));
        assert_eq!(text.last().unwrap(), "└───────┴─────┘");
        assert!(text.iter().all(|line| columns(line) == 15));
    }

    #[test]
    fn box_budget_includes_all_three_rules() {
        let rows = table(&[&["x"], &["x"]]);

        assert!(boxed_with_budget(&rows, 10, 30, &mut 0).is_some());
        assert!(boxed_with_budget(&rows, 10, 29, &mut 0).is_none());
    }

    #[test]
    fn the_budget_is_the_painted_cells_and_a_row_is_counted_before_it_is_kept() {
        let rows = table(&[&["A"], &["one two three"]]);
        let lines = boxed_with_budget(&rows, 10, 70, &mut 0).expect("a box that fits its budget");
        let text = texts(&lines);

        assert_eq!(
            text,
            [
                "┌────────┐",
                "│ A      │",
                "├────────┤",
                "│ one    │",
                "│ two    │",
                "│ three  │",
                "└────────┘",
            ]
        );
        assert_eq!(lines.len() * 10, 70);
        assert!(boxed_with_budget(&rows, 10, 69, &mut 0).is_none());
    }

    #[test]
    fn a_row_taller_than_the_paint_budget_shows_no_box() {
        let tall = "x".repeat(640_000);
        let rows = table(&[&["A"], &[tall.as_str()]]);

        assert!(boxed(&rows, 10, &mut 0).is_none());
    }

    #[test]
    fn a_row_longer_than_the_header_keeps_its_cells_in_columns() {
        let rows = table(&[&["A"], &["xx", "yy"]]);
        let text = texts(&boxed(&rows, 11, &mut 0).expect("a longer row still boxes"));

        assert_eq!(
            text,
            [
                "┌────┬────┐",
                "│ A  │    │",
                "├────┼────┤",
                "│ xx │ yy │",
                "└────┴────┘",
            ]
        );
    }

    #[test]
    fn when_columns_do_not_fit_the_cells_still_read_in_order() {
        let rows = super::super::format::markdown("| A | B |\n| - | - |\n| xx | yy |", 5, &mut 0);
        let text = rows.iter().map(Line::text).collect::<Vec<_>>().join("\n");

        assert!(!text.contains('┌'));
        assert!(text.find("xx").unwrap() < text.find("yy").unwrap());
    }
}
