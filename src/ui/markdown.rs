//! Markdown in the transcript: the markers come out and their text takes a
//! style, so a copied reply reads as the model wrote it. A fence keeps its
//! own rows, backticks and tag one to one, its backticks in the secondary
//! color and its content, tag included, in the foreground one, as written. A
//! table's rows are buffered and laid out in a box, a cell wraps inside its
//! column rather than the row breaking across the table, and a rule parts
//! each row from the next. A list keeps its marker in the accent, a quote is
//! indented, a rule is one row, and a setext underline turns the row above it
//! into a heading. Three things are kept or added: a heading keeps its `#`s
//! so its level shows, a link keeps its URL after the text that names it, and
//! that URL is set clickable where the terminal takes OSC 8. A row is still
//! one string, for the terminal to wrap and re-wrap.
use super::line::{Line, Style, safe};
use super::width::{char_columns, columns};
use std::ops::Range;

/// A table holds at most this many rows and this many bytes, so a stray pipe
/// cannot hold the rest of a reply back for long.
const TABLE_ROWS: usize = 200;
const TABLE_KEPT: usize = 64 * 1024;
/// The narrowest a table's column is squeezed to before its rows show as they
/// were written; a cell wider than its column wraps, so nothing is lost.
const CELL: usize = 3;
/// A table's box: the pipe down its sides and between its cells, the dash of
/// its rules, and the left, crossing and right characters of each rule.
const PIPE: char = '\u{2502}';
const DASH: char = '\u{2500}';
/// `┌ ┬ ┐`, the rule above the first row.
const TOP: (char, char, char) = ('\u{250c}', '\u{252c}', '\u{2510}');
/// `├ ┼ ┤`, a rule between two rows.
const MIDDLE: (char, char, char) = ('\u{251c}', '\u{253c}', '\u{2524}');
/// `└ ┴ ┘`, the rule under the last row.
const BOTTOM: (char, char, char) = ('\u{2514}', '\u{2534}', '\u{2518}');

/// The block a row opened, or the one still open: a fence holds the tag it
/// opened with, and a table is open while its rows wait to be aligned. The
/// other kinds are what the parser read last, which tells an indented row
/// after a list item from one that is code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Block {
    #[default]
    Text,
    Fence(String),
    List,
    Table,
}

/// The block parser, carried from one row to the next: what waits for the row
/// that ends it, and the row a setext underline would turn into a heading.
/// A fence that never closes ends with the text block, not the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blocks {
    block: Block,
    /// A table's rows as written, buffered until a row ends it.
    table: Vec<String>,
    /// The bytes `table` holds, so a long one ends the table, not the memory.
    kept: usize,
    /// The last text row, held until the next row says whether it was a
    /// heading's own row or the row under it is a rule.
    pending: Option<Line>,
    /// The row before this one was blank: an indented row after it is code.
    blank: bool,
    /// The columns the last row was pushed for, which is the width a table's
    /// own rows are laid out in.
    width: usize,
}

impl Blocks {
    /// The rows `text` adds to the transcript: none while a fence or a table
    /// is open, one for most rows, and one per table row when the table ends.
    /// The last text row stays pending, so an underline can turn it into a
    /// heading; `pending` and `flush` cover it.
    pub fn push(&mut self, text: &str, style: Style, width: usize) -> Vec<Line> {
        self.width = width;
        let mut rows = Vec::new();
        if text.trim().is_empty() {
            // A blank row ends a table and a paragraph, and never a fence.
            if !matches!(self.block, Block::Fence(_)) {
                rows.extend(self.close());
            }
            self.blank = true;
            return rows;
        }
        // Inside a fence every row is code, in the foreground color and
        // shown as written, until the row that closes it: its tag is the
        // fence's own and shows once.
        if let Block::Fence(_) = self.block {
            self.blank = false;
            match fence(text) {
                Some(_) => {
                    self.block = Block::Text;
                    rows.push(fence_row(text));
                }
                None => rows.push(Line::raw(Style::Plain, text.to_owned())),
            }
            return rows;
        }
        // A row that opens a fence, carrying the tag the model wrote.
        if let Some(tag) = fence(text) {
            rows.extend(self.close());
            rows.push(fence_row(text));
            self.block = Block::Fence(tag);
            self.blank = false;
            return rows;
        }
        // A table's rows are aligned together, so they wait for the row that
        // ends the table.
        if let Block::Table = self.block {
            if pipe(text) && self.kept + text.len() <= TABLE_KEPT && self.table.len() < TABLE_ROWS {
                self.kept += text.len();
                self.table.push(text.to_owned());
                self.blank = false;
                return rows;
            }
            rows.extend(self.close());
        }
        if pipe(text) {
            rows.extend(self.close());
            self.kept = text.len();
            self.table.push(text.to_owned());
            self.block = Block::Table;
            self.blank = false;
            return rows;
        }
        // An underline turns the row above it into a heading, and is consumed.
        if let Some(line) = self.pending.as_ref().filter(|_| underline(text)) {
            let heading = Line::raw(Style::Accent, line.text());
            self.pending = None;
            self.block = Block::Text;
            self.blank = false;
            return vec![heading];
        }
        if rule(text) {
            rows.extend(self.pending.take());
            rows.push(Line::raw(Style::Accent, "\u{2500}".repeat(width.max(1))));
            self.block = Block::Text;
            self.blank = false;
            return rows;
        }
        if let Some((indent, marker, content)) = list(text) {
            rows.extend(self.pending.take());
            let pad = "  ".repeat(indent / 2);
            let mut line = Line(if pad.is_empty() {
                Vec::new()
            } else {
                vec![(Style::Plain, pad)]
            });
            line.0.push((Style::Accent, marker.to_owned()));
            line.0.push((style, " ".to_owned()));
            line.0.extend(spans(content, style).0);
            rows.push(line);
            self.block = Block::List;
            self.blank = false;
            return rows;
        }
        if let Some(content) = quote(text) {
            rows.extend(self.pending.take());
            let mut line = Line::raw(Style::Secondary, "  ".to_owned());
            line.0.extend(spans(content, Style::Secondary).0);
            rows.push(line);
            self.block = Block::Text;
            self.blank = false;
            return rows;
        }
        // Four spaces after a blank row, where no list item came before it.
        if self.blank && !matches!(self.block, Block::List) && text.starts_with("    ") {
            rows.push(Line::raw(Style::Secondary, text.to_owned()));
            self.block = Block::Text;
            self.blank = false;
            return rows;
        }
        if let Some(rest) = heading(text) {
            rows.extend(self.pending.take());
            self.block = Block::Text;
            self.blank = false;
            if rest.trim().is_empty() {
                return rows;
            }
            // The whole row is the heading, not only its `#`s: the text is
            // parsed, its own markup and all, over the accent.
            rows.push(spans(text, Style::Accent));
            return rows;
        }
        // A text row waits: the next row may be the underline that makes it a
        // heading.
        let line = spans(text, style);
        rows.extend(self.pending.take());
        self.block = Block::Text;
        self.blank = false;
        if !line.text().is_empty() {
            self.pending = Some(line);
        }
        rows
    }
    /// The last row the parser read, still waiting for the row that would
    /// turn it into a heading.
    pub fn pending(&self) -> Option<&Line> {
        self.pending.as_ref()
    }
    /// Every row the parser still holds, for the end of a text block: the
    /// table's aligned rows, then the pending row.
    pub fn flush(&mut self) -> Vec<Line> {
        let rows = self.close();
        self.kept = 0;
        self.pending = None;
        self.block = Block::Text;
        self.blank = false;
        rows
    }
    /// The rows a block's end adds: the table's, then the pending text row.
    fn close(&mut self) -> Vec<Line> {
        let mut rows = Vec::new();
        if !self.table.is_empty() {
            let rows_written = std::mem::take(&mut self.table);
            self.kept = 0;
            rows.extend(table(&rows_written, self.width));
        }
        rows.extend(self.pending.take());
        if matches!(self.block, Block::Table) {
            self.block = Block::Text;
        }
        rows
    }
}

/// A fence's own row: its backticks in the secondary color, so they read as
/// the fence's frame, and the tag after them in the foreground color, as the
/// content under it is.
fn fence_row(text: &str) -> Line {
    let indent = text.len() - text.trim_start_matches(' ').len();
    let rest = &text[indent..];
    let size = rest.bytes().take_while(|byte| *byte == b'`').count();
    let mut line = Line::raw(Style::Plain, text[..indent].to_owned());
    line.0.push((Style::Secondary, rest[..size].to_owned()));
    line.0.push((Style::Plain, rest[size..].to_owned()));
    line.0.retain(|(_, text)| !text.is_empty());
    line
}

/// The tag of a fence row: three or more backticks, after at most three
/// spaces, then the tag the model wrote. Empty when it wrote none.
fn fence(text: &str) -> Option<String> {
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &text[indent..];
    let size = rest.bytes().take_while(|byte| *byte == b'`').count();
    (size >= 3).then(|| rest[size..].trim().to_owned())
}

/// Whether a row is a table row: it opens and closes with a pipe.
fn pipe(text: &str) -> bool {
    let text = text.trim();
    text.len() > 1 && text.starts_with('|') && text.ends_with('|')
}

/// Whether a row underlines the row above it: `=` or `-`, alone on the row.
fn underline(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && (text.bytes().all(|byte| byte == b'=') || text.bytes().all(|byte| byte == b'-'))
}

/// Whether a row is a rule: three or more of `-`, `*` or `_`, and nothing
/// else on the row.
fn rule(text: &str) -> bool {
    let text = text.trim();
    text.len() >= 3
        && ['-', '*', '_']
            .iter()
            .any(|mark| text.chars().all(|ch| ch == *mark))
}

/// The indent, marker and content of a list row: `-`, `*`, `+`, `N.` or `N)`
/// after at most three spaces, with one space after it. `-3` is a number and
/// `*` alone is not a list.
fn list(text: &str) -> Option<(usize, &str, &str)> {
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &text[indent..];
    let sized = match rest.as_bytes().first()? {
        b'-' | b'*' | b'+' => 1,
        b'0'..=b'9' => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            match rest.as_bytes().get(digits) {
                Some(b'.' | b')') => digits + 1,
                _ => return None,
            }
        }
        _ => return None,
    };
    let content = rest.get(sized..)?.strip_prefix(' ')?;
    Some((indent, &rest[..sized], content))
}

/// The content of a quote row: `>` and the one space after it go.
fn quote(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// A table's rows, laid out in columns: the delimiter row is consumed, each
/// column is as wide as its widest cell, the header is bold, a rule sets every
/// row apart from the next, and a row shorter than the rows beside it is
/// padded. A cell wider than its column wraps inside it, so no text is
/// dropped. The table is squeezed to `width` columns; one with more columns
/// than `width` can hold shows as it was written.
fn table(rows: &[String], width: usize) -> Vec<Line> {
    let cells: Vec<Vec<String>> = rows.iter().map(|row| cells(row)).collect();
    let delimiter = cells.len() > 1 && cells[1].iter().all(|cell| dashed(cell));
    let body: Vec<&Vec<String>> = (cells.iter().enumerate())
        .filter(|(index, _)| !(delimiter && *index == 1))
        .map(|(_, row)| row)
        .collect();
    let count = body.iter().map(|row| row.len()).max().unwrap_or(0);
    let mut widths = vec![0; count];
    for row in &body {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(columns(cell));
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
        return (rows.iter())
            .map(|row| Line::new(Style::Plain, row))
            .collect();
    }
    if body.is_empty() {
        return Vec::new();
    }
    // The box closes on every side, so a table reads as one block even when a
    // row inside it wraps.
    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(edge(&widths, TOP));
    for (index, row) in body.iter().enumerate() {
        let style = match (delimiter, index) {
            (true, 0) => Style::Bold,
            _ => Style::Plain,
        };
        // Each cell's own rows, wrapped to its column: the tallest one sets
        // the row's height and the others are padded, so the pipes line up
        // through every row the cell takes.
        let folded: Vec<Vec<Line>> = (widths.iter().enumerate())
            .map(|(column, width)| {
                let cell = row.get(column).map(String::as_str).unwrap_or("");
                wrap_cell(&spans(&safe(cell), style), *width)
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
                    line.0.push((style, " ".repeat(width - shown)));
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

/// The rows a cell's spans take in `width` columns: a row ends after the last
/// space that fits, and a word longer than the row is cut where the row fills,
/// so the cell's text is all kept and the column never opens.
fn wrap_cell(cell: &Line, width: usize) -> Vec<Line> {
    let width = width.max(1);
    // The cell as words, each with the styles it keeps, and each space a word
    // of its own so a break can drop it.
    let mut words: Vec<Vec<(char, Style)>> = Vec::new();
    let mut word: Vec<(char, Style)> = Vec::new();
    for (style, text) in &cell.0 {
        for ch in text.chars() {
            match ch {
                ' ' => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    words.push(vec![(ch, *style)]);
                }
                _ => word.push((ch, *style)),
            }
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut rows: Vec<Vec<(char, Style)>> = vec![Vec::new()];
    let mut used = 0;
    for word in words {
        let cells: usize = word.iter().map(|(ch, _)| char_columns(*ch)).sum();
        let space = word.len() == 1 && word[0].0 == ' ';
        if used > 0 {
            if used + cells <= width {
                rows.last_mut().unwrap().extend(word);
                used += cells;
                continue;
            }
            // The word starts the next row, and the space it broke at goes.
            rows.push(Vec::new());
            used = 0;
            if space {
                continue;
            }
        } else if space {
            continue;
        }
        // A word wider than its column is cut where the row fills.
        for (ch, style) in word {
            let cells = char_columns(ch);
            if used + cells > width && used > 0 {
                rows.push(Vec::new());
                used = 0;
            }
            rows.last_mut().unwrap().push((ch, style));
            used += cells;
        }
    }
    (rows.into_iter())
        .map(|row| {
            let mut line = Line(Vec::new());
            for (ch, style) in row {
                push(&mut line, style, ch.to_string());
            }
            line
        })
        .collect()
}

/// The cells of a table row: the pipes at its ends go, and the ones between
/// split it.
fn cells(row: &str) -> Vec<String> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = row.strip_suffix('|').unwrap_or(row);
    (row.split('|'))
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// Whether a cell is part of a table's delimiter row: dashes with colons for
/// the alignment the rows do not show.
fn dashed(cell: &str) -> bool {
    let dashes = cell.trim_matches(':');
    !dashes.is_empty() && dashes.chars().all(|ch| ch == '-')
}

/// What an ATX heading says after its `#`s and the space: the `#`s stay, so
/// the level survives the styling and a copy. `#tag` is text, not a heading.
fn heading(text: &str) -> Option<&str> {
    let hashes = text.bytes().take_while(|byte| *byte == b'#').count();
    let rest = text.get(hashes..)?;
    ((1..=6).contains(&hashes) && rest.starts_with(' ')).then_some(rest)
}

/// `text` as spans: its markers removed, its escapes resolved, the styles
/// those markers pick, and a link's URL after its text.
fn spans(text: &str, style: Style) -> Line {
    let chars: Vec<char> = text.chars().collect();
    let mut line = Line(Vec::new());
    inline(&chars, 0, chars.len(), style, &mut line);
    line
}

/// The spans `chars[from..to]` become, in `style` and the styles nested in
/// it. A marker with no closer on the line shows as it is, so a lone `*` is
/// safe, and so is a name like `snake_case`.
fn inline(chars: &[char], from: usize, to: usize, style: Style, line: &mut Line) {
    let mut plain = String::new();
    let mut at = from;
    while at < to {
        let ch = chars[at];
        // A backslash makes the punctuation after it text, and goes itself.
        if ch == '\\' {
            match chars.get(at + 1).filter(|next| next.is_ascii_punctuation()) {
                Some(next) => {
                    plain.push(*next);
                    at += 2;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // A code span's text is literal, in the accent color.
        if ch == '`' {
            let size = run(chars, at, '`', to);
            match code(chars, at, size, to) {
                Some((content, next)) => {
                    take(line, style, &mut plain);
                    push(line, Style::Accent, copied(chars, content));
                    at = next;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // Bold, italic, and the two together, nested and in any order.
        if ch == '*' || ch == '_' {
            let size = run(chars, at, ch, to);
            match quoted(chars, at, ch, size, to) {
                Some((content, next)) => {
                    take(line, style, &mut plain);
                    inline(
                        chars,
                        content.start,
                        content.end,
                        emphasis(style, size),
                        line,
                    );
                    at = next;
                }
                None => {
                    plain.push(ch);
                    at += 1;
                }
            }
            continue;
        }
        // `[text](url)` shows its text, then its URL, which is the link.
        if ch == '['
            && let Some((label, url, next)) = link(chars, at, to)
        {
            take(line, style, &mut plain);
            inline(chars, label.start, label.end, style, line);
            push(line, style, " (".into());
            push(line, Style::Link, copied(chars, url));
            push(line, style, ")".into());
            at = next;
            continue;
        }
        // `<url>` is its own text and its own link.
        if ch == '<'
            && let Some((url, next)) = autolink(chars, at, to)
        {
            take(line, style, &mut plain);
            push(line, Style::Link, copied(chars, url));
            at = next;
            continue;
        }
        plain.push(ch);
        at += 1;
    }
    take(line, style, &mut plain);
}

/// How many `marker` characters the run at `at` holds, up to `to`.
fn run(chars: &[char], at: usize, marker: char, to: usize) -> usize {
    (at..to).take_while(|index| chars[*index] == marker).count()
}

/// The content the `size` backticks at `at` open, and where the line goes
/// after them. A run of exactly that many closes it; one space at each end of
/// the content goes, as CommonMark has it.
fn code(chars: &[char], at: usize, size: usize, to: usize) -> Option<(Range<usize>, usize)> {
    let start = at + size;
    let mut end = start;
    while end < to {
        if chars[end] == '`' {
            let found = run(chars, end, '`', to);
            if found == size {
                let (first, last) = (chars[start], chars[end - 1]);
                let content = start..end;
                let content = match end > start + 1 && first == ' ' && last == ' ' {
                    true => start + 1..end - 1,
                    false => content,
                };
                return (end > start).then_some((content, end + size));
            }
            end += found;
            continue;
        }
        end += 1;
    }
    None
}

/// The content `size` copies of `marker` at `at` open, and where the line goes
/// after its closer, when one closes on this line: an opener followed by text,
/// a closer with text before it, and no closer that a backslash makes text.
/// An underscore inside a word stays: `snake_case` is a name, not emphasis.
fn quoted(
    chars: &[char],
    at: usize,
    marker: char,
    size: usize,
    to: usize,
) -> Option<(Range<usize>, usize)> {
    let start = at + size;
    if start >= to || chars[start].is_whitespace() {
        return None;
    }
    if marker == '_' && at > 0 && chars[at - 1].is_alphanumeric() {
        return None;
    }
    let mut end = start + 1;
    while end + size <= to {
        let closes = chars[end..end + size].iter().all(|ch| *ch == marker)
            && !chars[end - 1].is_whitespace()
            && !escaped(chars, end)
            && (marker != '_' || !chars.get(end + size).is_some_and(|ch| ch.is_alphanumeric()));
        if closes {
            return Some((start..end, end + size));
        }
        end += 1;
    }
    None
}

/// Whether a backslash just before `at` makes the character there text. An
/// even number of them is text itself, and escapes nothing.
fn escaped(chars: &[char], at: usize) -> bool {
    let mut back = 0;
    while at > back && chars[at - back - 1] == '\\' {
        back += 1;
    }
    back % 2 == 1
}

/// The style `size` markers pick over `base`: one is italic, two bold, three
/// both, and a marker inside emphasis carries the one around it too.
fn emphasis(base: Style, size: usize) -> Style {
    let bold = size >= 2 || matches!(base, Style::Bold | Style::BoldItalic);
    let italic = size % 2 == 1 || matches!(base, Style::Italic | Style::BoldItalic);
    match (bold, italic) {
        (true, true) => Style::BoldItalic,
        (true, false) => Style::Bold,
        (false, true) => Style::Italic,
        (false, false) => base,
    }
}

/// The label and URL of the inline link `[label](url)` at `at`, and where the
/// line goes after it: a label with no bracket of its own, and a URL with no
/// space and no parenthesis in it.
fn link(chars: &[char], at: usize, to: usize) -> Option<(Range<usize>, Range<usize>, usize)> {
    let label_end = (at + 1..to).find(|end| matches!(chars[*end], '[' | ']'))?;
    if chars[label_end] != ']' || chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let (url_start, url_end) = (label_end + 2, {
        let end = (label_end + 2..to).find(|end| matches!(chars[*end], '(' | ')'))?;
        if chars[end] != ')' {
            return None;
        }
        end
    });
    let url = &chars[url_start..url_end];
    let usable = label_end > at + 1 && !url.is_empty() && !url.iter().any(|ch| ch.is_whitespace());
    usable.then(|| (at + 1..label_end, url_start..url_end, url_end + 1))
}

/// The URL of the autolink `<scheme:rest>` at `at`, and where the line goes
/// after it: a scheme of two to thirty-two letters, digits, `+`, `.` or `-`,
/// a colon, a rest with no space in it, and nothing else inside the brackets.
fn autolink(chars: &[char], at: usize, to: usize) -> Option<(Range<usize>, usize)> {
    let end = (at + 1..to).find(|end| matches!(chars[*end], '<' | '>'))?;
    if chars[end] != '>' {
        return None;
    }
    let inner = &chars[at + 1..end];
    let colon = inner.iter().position(|ch| *ch == ':')?;
    let scheme = &inner[..colon];
    let spelled = scheme.first().is_some_and(char::is_ascii_alphabetic)
        && scheme
            .iter()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'));
    let usable = (2..=32).contains(&colon)
        && spelled
        && inner.len() > colon + 1
        && !inner[colon + 1..].iter().any(|ch| ch.is_whitespace());
    usable.then(|| (at + 1..end, end + 1))
}

/// `chars` in `range` as a string.
fn copied(chars: &[char], range: Range<usize>) -> String {
    chars[range].iter().collect()
}

/// Add the plain text collected so far, if any.
fn take(line: &mut Line, style: Style, plain: &mut String) {
    if !plain.is_empty() {
        push(line, style, std::mem::take(plain));
    }
}

/// Add one span, onto the span before it when that one is styled the same:
/// bold inside bold is one span of bold.
fn push(line: &mut Line, style: Style, text: String) {
    match line.0.last_mut() {
        Some((last, held)) if *last == style => held.push_str(&text),
        _ => line.0.push((style, text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The width a block is laid out for here: a table's columns, and a rule.
    const WIDE: usize = 80;

    /// Every row a text of several rows becomes, block state and all, with
    /// the row the parser holds back flushed.
    fn all(text: &str) -> Vec<Line> {
        all_at(text, WIDE)
    }

    /// `all`, for a screen `width` columns wide.
    fn all_at(text: &str, width: usize) -> Vec<Line> {
        let mut blocks = Blocks::default();
        let mut rows = Vec::new();
        for line in text.split('\n') {
            rows.extend(blocks.push(line, Style::Plain, width));
        }
        rows.extend(blocks.flush());
        rows
    }

    /// The one row `text` becomes.
    fn rendered(text: &str) -> Line {
        let mut rows = all(text);
        assert_eq!(rows.len(), 1, "{text:?}");
        rows.pop().unwrap()
    }

    /// The text of every row.
    fn texts(rows: &[Line]) -> Vec<String> {
        rows.iter().map(Line::text).collect()
    }

    /// The spans of one row, as (style, text) pairs.
    fn spans(text: &str) -> Vec<(Style, String)> {
        rendered(text).0
    }

    #[test]
    fn markers_go_and_their_text_takes_the_style_they_pick() {
        assert_eq!(
            spans("a **bold** *italic* `code` end"),
            [
                (Style::Plain, "a ".into()),
                (Style::Bold, "bold".into()),
                (Style::Plain, " ".into()),
                (Style::Italic, "italic".into()),
                (Style::Plain, " ".into()),
                (Style::Accent, "code".into()),
                (Style::Plain, " end".into()),
            ]
        );
        assert_eq!(rendered("__bold__ _italic_").0.len(), 3);
    }

    #[test]
    fn emphasis_nests_and_bold_and_italic_combine() {
        assert_eq!(spans("***both***"), [(Style::BoldItalic, "both".into())]);
        assert_eq!(
            spans("**bold _italic_ inside**"),
            [
                (Style::Bold, "bold ".into()),
                (Style::BoldItalic, "italic".into()),
                (Style::Bold, " inside".into()),
            ]
        );
        assert_eq!(
            spans("_italic **bold** inside_"),
            [
                (Style::Italic, "italic ".into()),
                (Style::BoldItalic, "bold".into()),
                (Style::Italic, " inside".into()),
            ]
        );
        // The same marker twice over is still the style it names.
        assert_eq!(spans("**a __b__ c**"), [(Style::Bold, "a b c".into())]);
    }

    #[test]
    fn a_backslash_makes_punctuation_text() {
        assert_eq!(
            spans("\\*not italic\\*"),
            [(Style::Plain, "*not italic*".into())]
        );
        assert_eq!(spans("a \\\\ b"), [(Style::Plain, "a \\ b".into())]);
        assert_eq!(
            spans("\\`not code\\`"),
            [(Style::Plain, "`not code`".into())]
        );
        // A backslash before a letter is itself.
        assert_eq!(spans("\\d and \\n"), [(Style::Plain, "\\d and \\n".into())]);
        // An escaped closer does not close: the markers stay as they are.
        assert_eq!(rendered("*a\\* b").text(), "*a* b");
    }

    #[test]
    fn a_link_shows_its_text_then_its_url_and_marks_it_a_link() {
        assert_eq!(
            spans("[the spec](https://spec.commonmark.org)"),
            [
                (Style::Plain, "the spec (".into()),
                (Style::Link, "https://spec.commonmark.org".into()),
                (Style::Plain, ")".into()),
            ]
        );
        assert_eq!(
            spans("<https://commonmark.org>"),
            [(Style::Link, "https://commonmark.org".into())]
        );
        // A label keeps its own emphasis, and the row still reads as text.
        assert_eq!(
            spans("**[a](u)**"),
            [
                (Style::Bold, "a (".into()),
                (Style::Link, "u".into()),
                (Style::Bold, ")".into()),
            ]
        );
        for text in [
            "[no url]",
            "[no close](url",
            "[](url)",
            "[a] (url)",
            "[a](u v)",
            "<not a scheme>",
            "<>",
        ] {
            assert_eq!(rendered(text).text(), text, "{text}");
        }
        assert_eq!(rendered("[a](u)").text(), "a (u)");
    }

    #[test]
    fn a_heading_row_is_accent_throughout_and_keeps_its_hashes() {
        assert_eq!(
            all("# Title"),
            [Line::raw(Style::Accent, "# Title".into())],
            "the whole row is the heading, not only its `#`s"
        );
        // Its own inline markup is parsed over the accent.
        assert_eq!(
            all("## a **b**")[0].0,
            [(Style::Accent, "## a ".into()), (Style::Bold, "b".into()),]
        );
        assert_eq!(all("#notes"), [Line::raw(Style::Plain, "#notes".into())]);
    }

    #[test]
    fn a_heading_keeps_its_hashes_and_a_tag_is_text() {
        // A heading row's `#`s are part of its accent, so its level reads in
        // the transcript and in a copy; its own markup is parsed on top.
        assert_eq!(
            all("## Notes"),
            [Line::raw(Style::Accent, "## Notes".into())]
        );
        assert_eq!(
            all("## a **b**")[0].0,
            [(Style::Accent, "## a ".into()), (Style::Bold, "b".into())]
        );
        assert_eq!(spans("#notes"), [(Style::Plain, "#notes".into())]);
        assert_eq!(
            all("#notes"),
            [Line::raw(Style::Plain, "#notes".into())],
            "not a heading: no space after the hash"
        );
        assert_eq!(
            spans("####### seven"),
            [(Style::Plain, "####### seven".into())]
        );
        // Nothing left to show: no row appears.
        assert!(all("# ").is_empty());
    }

    #[test]
    fn code_spans_match_their_own_run_of_backticks() {
        assert_eq!(
            spans("``a `tick` inside``"),
            [(Style::Accent, "a `tick` inside".into())]
        );
        // One space at each end goes, so the padding for nested ticks reads
        // as the code does.
        assert_eq!(spans("`` spaced ``"), [(Style::Accent, "spaced".into())]);
        assert_eq!(spans("`a`"), [(Style::Accent, "a".into())]);
    }

    #[test]
    fn unmatched_and_intraword_markers_stay() {
        for text in [
            "2 * 3 * 4",
            "snake_case_name",
            "a `lone backtick",
            "**",
            "* a * b",
            "list * item",
            "a __ b __ c",
            "<https://a b>",
        ] {
            assert_eq!(rendered(text).text(), text, "{text}");
        }
    }

    #[test]
    fn a_fence_keeps_its_rows_and_its_tag_one_to_one() {
        let mut blocks = Blocks::default();
        // The opening row keeps the tag the model wrote, in the foreground
        // color, under backticks in the secondary one.
        assert_eq!(
            blocks.push("```json", Style::Plain, WIDE),
            [Line::raw(Style::Secondary, "```".into()).and(Style::Plain, "json".into())]
        );
        // Its content is shown as written, unparsed, in the foreground color.
        assert_eq!(
            blocks.push("let x = **raw**; `y`", Style::Plain, WIDE),
            [Line::raw(Style::Plain, "let x = **raw**; `y`".into())]
        );
        assert_eq!(
            blocks.push("```", Style::Plain, WIDE),
            [Line::raw(Style::Secondary, "```".into())]
        );
        // The fence holds nothing after its closing row.
        assert!(blocks.pending().is_none());
        assert_eq!(blocks.push("plain **text**", Style::Plain, WIDE), []);
        assert_eq!(
            blocks.flush(),
            [Line::raw(Style::Plain, "plain ".into()).and(Style::Bold, "text".into())]
        );
    }

    #[test]
    fn a_fence_left_open_ends_with_the_text_block() {
        let mut blocks = Blocks::default();
        blocks.push("```", Style::Plain, WIDE);
        blocks.push("still code", Style::Plain, WIDE);
        assert!(blocks.flush().is_empty(), "nothing is added for a fence");
        // The next block starts as text, not code.
        assert_eq!(
            blocks.push("plain", Style::Plain, WIDE),
            [],
            "text waits for the row that would head it"
        );
        assert_eq!(blocks.flush(), [Line::raw(Style::Plain, "plain".into())]);
    }

    #[test]
    fn a_bullet_keeps_its_marker_in_the_accent() {
        let line = rendered("- one **two**");
        assert_eq!(line.text(), "- one two");
        assert_eq!(line.0[0], (Style::Accent, "-".into()));
        assert!(line.0.contains(&(Style::Bold, "two".into())));
        // Two columns per level, and the marker sits after them.
        assert_eq!(rendered("  - two").text(), "  - two");
        assert_eq!(rendered("   - three").text(), "  - three");
        assert_eq!(rendered("10. ten").text(), "10. ten");
        assert_eq!(rendered("3) three").text(), "3) three");
        // A number, or a marker with no space after it, is text.
        assert_eq!(rendered("-3 below zero").text(), "-3 below zero");
        assert_eq!(rendered("*").text(), "*");
        // The nested span after the marker keeps its own style.
        assert_eq!(rendered("- `a`").0[2], (Style::Accent, "a".into()));
    }

    #[test]
    fn a_quote_is_indented_and_secondary() {
        assert_eq!(rendered("> quoted **bold**").text(), "  quoted bold");
        assert_eq!(rendered("> a").0[0], (Style::Secondary, "  ".into()));
        assert_eq!(rendered(">a").text(), "  a");
        assert_eq!(rendered(">").text(), "  ");
    }

    #[test]
    fn a_rule_is_one_row_of_its_own() {
        for mark in ["---", "***", "___", "- - -"] {
            let line = rendered(mark);
            if mark == "- - -" {
                assert_eq!(line.text(), mark, "spaces between the marks are text");
            } else {
                assert_eq!(line.text(), "\u{2500}".repeat(WIDE));
                assert_eq!(line.0, [(Style::Accent, "\u{2500}".repeat(WIDE))]);
            }
        }
        assert_eq!(rendered("--").text(), "--", "two are not a rule");
    }

    #[test]
    fn an_underline_turns_the_row_above_it_into_a_heading() {
        assert_eq!(texts(&all("Title\n===")), ["Title"]);
        assert_eq!(all("Title\n===")[0].0, [(Style::Accent, "Title".into())]);
        // Under a setext heading the row is consumed; alone, `---` is a rule.
        assert_eq!(texts(&all("Sub\n---")), ["Sub"]);
        assert_eq!(all("---")[0].text(), "\u{2500}".repeat(WIDE));
        // The paragraph's own rows stay: only the row right above goes.
        assert_eq!(texts(&all("one\ntwo\n===")), ["one", "two"]);
    }

    /// The cells of a laid-out table row, cut at the pipes it keeps.
    fn row_cells(row: &str) -> Vec<String> {
        row.trim_matches(PIPE)
            .split(PIPE)
            .map(|cell| cell.trim().to_owned())
            .collect()
    }

    /// Whether `ch` is one of the box's own vertical marks, at a side or a
    /// crossing.
    fn vertical(ch: char) -> bool {
        matches!(
            ch,
            PIPE | '\u{250c}'
                | '\u{252c}'
                | '\u{2510}'
                | '\u{251c}'
                | '\u{253c}'
                | '\u{2524}'
                | '\u{2514}'
                | '\u{2534}'
                | '\u{2518}'
        )
    }

    /// Whether `row` is one of the box's rules: only its marks and dashes.
    fn is_rule(row: &str) -> bool {
        row.chars().all(|ch| vertical(ch) || ch == DASH)
    }

    /// The screen columns the box's vertical marks of a laid-out row stand in.
    /// Every row of one table, rules included, gives the same list.
    fn marks(row: &str) -> Vec<usize> {
        let mut at = 0;
        let mut out = Vec::new();
        for ch in row.chars() {
            if vertical(ch) {
                out.push(at);
            }
            at += char_columns(ch);
        }
        out
    }

    #[test]
    fn a_table_aligns_its_columns_and_consumes_the_delimiter_row() {
        let rows = all("| a | bbbb |\n|---|:---:|\n| cc | d |");
        // The box, the bold header, the rule under it, then the body.
        assert_eq!(
            texts(&rows),
            [
                "┌────┬──────┐",
                "│ a  │ bbbb │",
                "├────┼──────┤",
                "│ cc │ d    │",
                "└────┴──────┘",
            ]
        );
        // The header is bold, and the box itself stays plain.
        assert_eq!(rows[0].0, [(Style::Plain, "┌────┬──────┐".into())]);
        assert!(rows[1].0.contains(&(Style::Bold, "a".into())));
        assert_eq!(rows[2].0, [(Style::Plain, "├────┼──────┤".into())]);
        assert!(rows[3].0.contains(&(Style::Plain, "cc".into())));
        // A block of pipes with no delimiter row is still laid out in the
        // box, but its first row is no header: none of it is bold.
        assert_eq!(
            texts(&all("| a | b |\n| c | d |")),
            [
                "┌───┬───┐",
                "│ a │ b │",
                "├───┼───┤",
                "│ c │ d │",
                "└───┴───┘",
            ]
        );
        assert!(
            all("| a | b |\n| c | d |")[1]
                .0
                .iter()
                .all(|(style, _)| *style == Style::Plain),
            "no header, so nothing is bold"
        );
    }

    #[test]
    fn a_rule_sets_every_table_row_apart_from_the_next() {
        // Three rows, so two rules inside the box: the header's, and the one
        // between the two body rows.
        let rows = all("| a | b |\n|---|---|\n| c | d |\n| e | f |");
        assert_eq!(
            texts(&rows),
            [
                "┌───┬───┐",
                "│ a │ b │",
                "├───┼───┤",
                "│ c │ d │",
                "├───┼───┤",
                "│ e │ f │",
                "└───┴───┘",
            ]
        );
        // The rule is plain and as wide as the rows it parts.
        assert_eq!(rows[4].0, [(Style::Plain, "├───┼───┤".into())]);
        // A row that wraps is parted from the next after its last row, not
        // between the rows it takes.
        let rows = all_at("| a | b |\n|---|---|\n| c | one two three |\n| d | e |", 14);
        let shown = texts(&rows);
        // The top, the header, the rule under it, the three rows the wrapped
        // row takes, the rule after them, the last row, and the bottom.
        assert_eq!(shown.len(), 9, "{shown:?}");
        assert_eq!(
            shown.iter().filter(|row| is_rule(row)).count(),
            4,
            "{shown:?}"
        );
        assert_eq!(row_cells(&shown[4]), ["", "two"]);
    }

    #[test]
    fn a_cell_wider_than_its_column_wraps_inside_it_and_keeps_every_word() {
        let rows = all_at("| a | b |\n|---|---|\n| c | one two three four |", 20);
        let shown = texts(&rows);
        // Every row is the same width, with its pipes in the same columns.
        assert!(
            shown.iter().all(|row| columns(row) == columns(&shown[0])),
            "{shown:?}"
        );
        assert!(
            shown.iter().all(|row| marks(row) == marks(&shown[0])),
            "{shown:?}"
        );
        assert!(columns(&shown[0]) <= 20, "{shown:?}");
        // The top, the header, the rule, the rows the one body row takes, and
        // the bottom: the cell's words in order, none of them cut.
        assert_eq!(row_cells(&shown[1]), ["a", "b"]);
        assert!(
            is_rule(&shown[2]) && shown[2].contains('\u{253c}'),
            "{shown:?}"
        );
        let body: Vec<String> = (shown[3..shown.len() - 1].iter())
            .map(|row| row_cells(row)[1].clone())
            .filter(|cell| !cell.is_empty())
            .collect();
        assert_eq!(body.join(" "), "one two three four");
        assert_eq!(row_cells(&shown[3])[0], "c");
    }

    #[test]
    fn a_table_is_squeezed_to_the_width_it_is_given() {
        // A table that fits as written is not squeezed at all.
        let rows = all_at("| a | b |\n|---|---|\n| cc | d |", 40);
        assert_eq!(row_cells(&texts(&rows)[1]), ["a", "b"]);
        assert_eq!(texts(&rows)[1], "│ a  │ b │");
        // A narrower screen keeps the rows inside it, wrapping the cells.
        let long = "y".repeat(200);
        let rows = all_at(&format!("| a | b |\n|-|-|\n| short | {long} |"), 40);
        let shown = texts(&rows);
        assert!(shown.iter().all(|row| columns(row) <= 40), "{shown:?}");
        assert_eq!(
            shown.iter().filter(|row| row.contains('y')).count(),
            8,
            "{shown:?}"
        );
        assert_eq!(
            shown
                .iter()
                .map(|row| row.matches('y').count())
                .sum::<usize>(),
            200,
            "no cell text goes"
        );
        assert!(shown[3].starts_with("│ short │ yyy"), "{shown:?}");
        // Twenty columns leave no room for a cell at all, so the rows show as
        // they were written.
        let wide = format!("|{}", " x |".repeat(20));
        assert_eq!(texts(&all(&wide)), [wide.as_str()]);
    }

    #[test]
    fn a_rule_is_as_wide_as_the_screen_it_is_drawn_on() {
        assert_eq!(all_at("---", 20)[0].text(), "─".repeat(20));
        assert_eq!(all_at("---", 20)[0].0, [(Style::Accent, "─".repeat(20))]);
    }

    #[test]
    fn an_indented_row_is_code_only_after_a_blank_row() {
        assert_eq!(
            all("text\n\n    **raw**"),
            [
                Line::raw(Style::Plain, "text".into()),
                Line::raw(Style::Secondary, "    **raw**".into()),
            ]
        );
        // After a list item the indented row still belongs to the item, so it
        // is parsed as text.
        assert_eq!(texts(&all("- item\n\n    **raw**")), ["- item", "    raw"]);
        // And without a blank row before it, the four spaces are text.
        assert_eq!(texts(&all("text\n    more")), ["text", "    more"]);
    }

    #[test]
    fn copy_is_the_source_without_the_markers_and_nothing_added() {
        let cases = [
            (
                "**a** and _b_ with `c` and 2 * 3",
                "a and b with c and 2 * 3",
            ),
            ("# Title", "# Title"),
            ("*one* __two__", "one two"),
            ("***both***", "both"),
            ("\\*star\\*", "*star*"),
            ("[spec](https://x)", "spec (https://x)"),
            ("plain", "plain"),
        ];
        for (source, copy) in cases {
            assert_eq!(rendered(source).text(), copy, "{source}");
        }
    }
}
