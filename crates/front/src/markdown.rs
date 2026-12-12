//! Markdown in the transcript: the markers come out and their text takes a
//! style, so a copied reply reads as the model wrote it. A fence keeps its
//! own rows, backticks and tag one to one, with its content as written. A
//! table's rows are reported cell by cell, for the grid to box and a page to
//! lay out. A list keeps its marker in the accent, a quote is indented, a rule
//! is one row, and a setext underline turns the row above it into a heading.
//! Three things are kept or added: a heading keeps its `#`s so its level
//! shows, a link keeps its URL after the text that names it, and that URL is
//! set clickable where the terminal takes OSC 8. A row is one logical line:
//! the width it is drawn at is the grid's, not the parser's.
use crate::{
    line::{Cell, Line, Link, Row, RowKind, Span, Style, safe_borrowed},
    source::{MapBuilder, NodeKind, Place, RowSource},
};
use std::ops::Range;

/// Raw parser lookahead is bounded independently of rendered row text. The
/// canonical assistant/live text validity bound is unchanged; escaping happens
/// only during materialization, never in retained parser state.
const RAW_BYTES: usize = lh_core::conversation::TEXT_LIMIT;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pending {
    text: String,
    style: Style,
}
impl Pending {
    fn row(&self) -> Row {
        let scanned = self.scan(self.style);
        let mut row = Row::new(RowKind::Paragraph, scanned.line);
        row.links = scanned.links;
        row.source = scanned.source;
        row
    }
    /// The row as the heading its underline makes it. Its own markers are
    /// parsed again over the accent, so a bold setext heading keeps its `**`
    /// and a copy can still reach it.
    fn heading(&self, level: u8) -> Row {
        let scanned = self.scan(Style::Heading);
        let mut row = Row::new(RowKind::Heading { level }, scanned.line);
        row.links = scanned.links;
        row.source = scanned.source;
        row
    }
    fn scan(&self, style: Style) -> Inline {
        spans_with(&safe_borrowed(&self.text), style)
    }
}

/// The block a row opened, or the one still open: a fence holds the tag it
/// opened with, a table is open while its rows wait for the row that ends it,
/// and an indented code block is open on the rows that follow its own. The
/// other kinds are what the parser read last, which tells an indented row after
/// a list item from one that is code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Block {
    #[default]
    Text,
    Fence,
    List,
    Table,
    /// Rows of an indented code block: every row indented as the one that
    /// opened it, and the blank rows between them, are its own.
    Code,
}

/// The columns a row starts with to be code, as a row is escaped for a
/// terminal: four spaces, or the tab that stands for them.
const INDENT: &str = "    ";

/// The block parser, carried from one row to the next: what waits for the row
/// that ends it, and the row a setext underline would turn into a heading.
/// A fence that never closes ends with the text block, not the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocks {
    block: Block,
    /// Only the first raw row waits for its possible delimiter. Every later
    /// table row streams directly into the same window, with no retained copy.
    table: Option<String>,
    /// The rows the open table has emitted, so each cell knows its row.
    table_row: u32,
    /// The last text row, held until the next row says whether it was a
    /// heading's own row or the row under it is a rule.
    pending: Option<Pending>,
    /// This is set when the row before was blank, which makes an indented row
    /// code.
    blank: bool,
}

/// A parser that has read nothing stands at the top of a document, and the top
/// of a document is where a block begins: the row above it is a blank one, so
/// an indented first row is code as an indented row after a blank row is.
impl Default for Blocks {
    fn default() -> Self {
        Self {
            block: Block::Text,
            table: None,
            table_row: 0,
            pending: None,
            blank: true,
        }
    }
}

impl Blocks {
    pub fn fenced(&self) -> bool {
        matches!(self.block, Block::Fence)
    }
    /// The rows `text` adds to the transcript: none while a fence or a table is
    /// open, one for most rows, and one per table row when the table ends. The
    /// last text row stays pending, so an underline can turn it into a heading,
    /// and `pending` and `flush` cover it. The rows carry no id, because the
    /// transcript numbers them as it appends them.
    pub fn push(&mut self, raw: &str, style: Style) -> lh_core::error::Result<Vec<Row>> {
        if raw.len() > RAW_BYTES {
            return Err(lh_core::error::Error::new("ProjectionLimit"));
        }

        let shown = safe_borrowed(raw);
        let text = shown.as_ref();
        let mut rows = Vec::new();

        if text.trim().is_empty() && !self.fenced() {
            rows.extend(self.close());
            self.blank = true;
            return Ok(rows);
        }

        if self.fenced() {
            rows.push(self.code(text));
        } else {
            self.outside(raw, text, style, &mut rows);
        }
        self.blank = false;

        Ok(rows)
    }

    /// A row inside a fence. Each is code, in the foreground color and
    /// shown as written, blank rows and their spaces too, until the row
    /// that closes it: its tag is the fence's own and shows once.
    fn code(&mut self, text: &str) -> Row {
        if fence(text).is_some() {
            self.block = Block::Text;
            return row(RowKind::FenceClose, fence_row(text));
        }

        row(RowKind::FenceBody, Line::raw(Style::Text, text.to_owned()))
    }

    /// Reads a row outside a fence as the first thing it can be.
    fn outside(&mut self, raw: &str, text: &str, style: Style, rows: &mut Vec<Row>) {
        // An indented code block goes on with the rows indented as it was,
        // whatever else one of them looks like.
        if matches!(self.block, Block::Code) && text.starts_with(INDENT) {
            let line = Line::raw(Style::Muted, text.to_owned());

            rows.push(row(RowKind::FenceBody, line));
            return;
        }

        if let Some(lang) = fence(text) {
            rows.extend(self.close());
            rows.push(row(RowKind::FenceOpen { lang }, fence_row(text)));
            self.block = Block::Fence;
            return;
        }

        if self.tabular(raw, text, rows) {
            return;
        }

        // The row before waited for this one: an underline makes it a
        // heading.
        if let Some(level) = underline_level(text)
            && let Some(held) = self.pending.take()
        {
            rows.push(held.heading(level));
            self.block = Block::Text;
            return;
        }

        // Whatever else this row is, the one before was no heading.
        rows.extend(self.pending.take().map(|held| held.row()));

        let listed = matches!(self.block, Block::List);
        self.block = Block::Text;

        if rule(text) {
            // The `─` row is chrome; the rule itself is still source.
            let source = RowSource::own("").prefixed(text.trim()).placed(Place::Rule);

            rows.push(row(RowKind::Rule, Line::raw(Style::Muted, String::new())).sourced(source));
        } else if let Some((indent, marker, content)) = list(text) {
            let scanned = spans_with(content, style);
            let kind = RowKind::List {
                indent: indent as u8,
                ordered: marker.as_bytes()[0].is_ascii_digit(),
                marker: marker.to_owned(),
            };
            let source = scanned
                .source
                .unwrap_or_else(|| RowSource::own(scanned.line.text()))
                .prefixed(format!("{}{marker} ", " ".repeat(indent)));

            rows.push(linked(kind, scanned.line, scanned.links).sourced(source));
            self.block = Block::List;
        } else if let Some(content) = quote(text) {
            let scanned = spans_with(content, Style::Muted);
            // The marker as written: `>x` keeps its one character, `> x` two.
            let prefix = text[..text.len() - content.len()].to_owned();
            let source = scanned
                .source
                .unwrap_or_else(|| RowSource::own(scanned.line.text()))
                .prefixed(prefix);

            rows.push(linked(RowKind::Quote, scanned.line, scanned.links).sourced(source));
        } else if self.blank && !listed && text.starts_with(INDENT) {
            // Four spaces after a blank row, with no list item before it, open
            // an indented code block: the rows indented as this one are its
            // own, and a blank row between them does not end it.
            let line = Line::raw(Style::Muted, text.to_owned());

            rows.push(row(RowKind::FenceBody, line));
            self.block = Block::Code;
        } else if let Some(rest) = heading(text) {
            // A heading of no words shows nothing. The whole row is the
            // heading, not only its `#`s: its own markup is parsed over
            // the accent.
            if !rest.trim().is_empty() {
                let level = (text.len() - rest.len()) as u8;
                let scanned = spans_with(text, Style::Heading);
                let mut row = linked(RowKind::Heading { level }, scanned.line, scanned.links);
                row.source = scanned.source;

                rows.push(row);
            }
        } else if !raw.is_empty() {
            // A text row waits: the next row may be the underline that
            // makes it a heading.
            let text = raw.to_owned();

            self.pending = Some(Pending { text, style });
        }
    }

    /// Takes the row if it is one of a table, and ends a table it is not
    /// of. Only a table's first row waits, for the row that says whether
    /// it is the header: column layout belongs to grid and document over
    /// the rows they hold, not to a table kept here.
    fn tabular(&mut self, raw: &str, text: &str, rows: &mut Vec<Row>) -> bool {
        let inside = matches!(self.block, Block::Table);

        if !pipe(text) {
            if inside {
                rows.extend(self.close());
            }
            return false;
        }

        if !inside {
            rows.extend(self.close());
            self.table = Some(raw.to_owned());
            self.block = Block::Table;
            return true;
        }

        if let Some(first) = self.table.take() {
            let delimiter = cells(text).all(dashed);

            rows.push(table_row(&first, delimiter, 0));
            self.table_row = 1;
            if delimiter {
                return true;
            }
        }
        rows.push(table_row(raw, false, self.table_row));
        self.table_row += 1;

        true
    }

    /// The last row the parser read, still waiting for the row that would turn
    /// it into a heading or make it a table's header.
    #[cfg(test)]
    fn pending(&self) -> Option<Row> {
        self.pending.as_ref().map(Pending::row).or_else(|| {
            self.table
                .as_ref()
                .map(|raw| table_row(raw, false, self.table_row))
        })
    }
    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.table.as_ref().map_or(0, String::capacity)
            + self.pending.as_ref().map_or(0, |held| held.text.capacity())
    }
    /// Every row the parser still holds, for the end of a text block: the
    /// table's rows, then the pending row.
    pub fn flush(&mut self) -> Vec<Row> {
        let rows = self.close();
        self.pending = None;
        self.block = Block::Text;
        self.blank = false;
        rows
    }
    fn close(&mut self) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Some(first) = self.table.take() {
            rows.push(table_row(&first, false, self.table_row));
            self.table_row = 0;
        }
        rows.extend(self.pending.take().map(|held| held.row()));
        if matches!(self.block, Block::Table) {
            self.block = Block::Text;
        }
        rows
    }
}

fn row(kind: RowKind, line: Line) -> Row {
    Row::new(kind, line)
}

/// A row with the links its line holds.
fn linked(kind: RowKind, line: Line, links: Vec<Link>) -> Row {
    let mut row = Row::new(kind, line);
    row.links = links;

    row
}

/// A fence's own row: its backticks in the secondary color read as the fence's
/// frame, and the tag after them is foreground, as the content under it is.
fn fence_row(text: &str) -> Line {
    let indent = text.len() - text.trim_start_matches(' ').len();
    let rest = &text[indent..];
    let size = rest.bytes().take_while(|byte| *byte == b'`').count();
    let mut line = Line::raw(Style::Text, text[..indent].to_owned());
    line.spans
        .push(Span::of(Style::Muted, rest[..size].to_owned()));
    line.spans
        .push(Span::of(Style::Text, rest[size..].to_owned()));
    line.spans.retain(|span| !span.text.is_empty());
    line
}

/// The tag of a fence row: three or more backticks, after at most three
/// spaces, then the tag the model wrote. Empty when it wrote none.
fn fence(text: &str) -> Option<Range<usize>> {
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &text[indent..];
    let size = rest.bytes().take_while(|byte| *byte == b'`').count();
    (size >= 3).then(|| {
        let tag = &rest[size..];
        let start = indent + size + tag.len() - tag.trim_start().len();
        start..start + tag.trim().len()
    })
}

/// Answers whether a row is a table row: it opens and closes with an unescaped
/// pipe.
fn pipe(text: &str) -> bool {
    let text = text.trim();
    text.len() > 1 && text.starts_with('|') && ends_with_unescaped_pipe(text)
}

/// The heading level a row underlines the row above it with: `=` for one, `-`
/// for two, and nothing for a row that is neither.
fn underline_level(text: &str) -> Option<u8> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|byte| byte == b'=') {
        return Some(1);
    }

    text.bytes().all(|byte| byte == b'-').then_some(2)
}

/// Answers whether a row is a rule: three or more of `-`, `*` or `_`, and
/// nothing else on the row.
fn rule(text: &str) -> bool {
    let text = text.trim();
    text.len() >= 3
        && ['-', '*', '_']
            .iter()
            .any(|mark| text.chars().all(|ch| ch == *mark))
}

/// Splits a list row into its indent, marker, and content: `-`, `*`, `+`, `N.`
/// or `N)` after at most three spaces, with one space after it. `-3` is a
/// number, and `*` alone is not a list.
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

/// Strips a quote row: the `>` and the one space after it go.
fn quote(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// A table's rows as table rows: the delimiter row is consumed, the header
/// row is bold, and each cell keeps its own inline styles. The grid boxes
/// them; a page lays them out as a `<table>`. The narrow fallback uses these
/// same cell spans, independent of storage fragmentation, with no raw-line
/// duplicate.
fn table_row(raw: &str, header: bool, row: u32) -> Row {
    let shown = safe_borrowed(raw);
    let style = if header { Style::Strong } else { Style::Text };
    let scanned: Vec<Inline> = cells(&shown)
        .map(|cell| table_cell_spans(cell, style))
        .collect();
    let columns = u32::try_from(scanned.len()).unwrap_or(u32::MAX);
    let cells = scanned
        .into_iter()
        .zip(0..)
        .map(|(scanned, col)| Cell {
            line: scanned.line,
            links: scanned.links,
            // A cell's place is what a copy of the table emits it by.
            source: scanned.source.map(|source| {
                source.placed(Place::Cell {
                    row,
                    col,
                    columns,
                    header,
                })
            }),
        })
        .collect();
    Row::new(RowKind::Table { header, cells }, Line::default())
}

/// Borrow cell slices while parsing; a punctuation-dense table never makes a
/// second vector of every cell string before creating its bounded row pieces.
fn cells(row: &str) -> impl Iterator<Item = &str> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = if ends_with_unescaped_pipe(row) {
        &row[..row.len() - 1]
    } else {
        row
    };
    Cells {
        rest: row,
        done: false,
    }
}

struct Cells<'a> {
    rest: &'a str,
    done: bool,
}

impl<'a> Iterator for Cells<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match next_cell_pipe(self.rest) {
            Some(at) => {
                let cell = self.rest[..at].trim();
                self.rest = &self.rest[at + 1..];
                Some(cell)
            }
            None => {
                self.done = true;
                Some(self.rest.trim())
            }
        }
    }
}

fn ends_with_unescaped_pipe(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.last() == Some(&b'|') && !escaped_byte(bytes, bytes.len() - 1)
}

fn escaped_byte(bytes: &[u8], at: usize) -> bool {
    let mut back = 0;
    while at > back && bytes[at - back - 1] == b'\\' {
        back += 1;
    }
    back % 2 == 1
}

/// Byte offset of the next unescaped `|` outside any matched backtick code span.
fn next_cell_pipe(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                at += if bytes.get(at + 1).is_some_and(u8::is_ascii_punctuation) {
                    2
                } else {
                    1
                };
            }
            b'`' => {
                let size = byte_run(bytes, at, b'`');
                at = close_backticks(bytes, at + size, size).unwrap_or(at + size);
            }
            b'|' => return Some(at),
            _ => at += 1,
        }
    }
    None
}

fn byte_run(bytes: &[u8], at: usize, needle: u8) -> usize {
    bytes[at..]
        .iter()
        .take_while(|byte| **byte == needle)
        .count()
}

/// Byte offset immediately after a closing backtick run of exact length `size`,
/// or `None` if no matching closer exists on the remainder of the row.
fn close_backticks(bytes: &[u8], start: usize, size: usize) -> Option<usize> {
    let mut at = start;
    while at < bytes.len() {
        if bytes[at] == b'`' {
            let found = byte_run(bytes, at, b'`');
            if found == size {
                return Some(at + found);
            }
            at += found;
            continue;
        }
        at += 1;
    }
    None
}

/// Answers whether a cell belongs to a table's delimiter row: dashes with
/// colons for the alignment the rows do not show.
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

/// What one row's inline scan produced: the spans it draws, the links they
/// hold, and where they were written when the row carries any marker.
struct Inline {
    line: Line,
    links: Vec<Link>,
    source: Option<RowSource>,
}

fn table_cell_spans(text: &str, style: Style) -> Inline {
    InlineOutput::parse_with(text, style, true).finish(text)
}

/// `text` as spans, with its markers removed, its escapes resolved, and the
/// styles those markers pick; the links hold the byte ranges of the line's text
/// that cover each label, and a link's URL follows the text that names it.
fn spans_with(text: &str, style: Style) -> Inline {
    InlineOutput::parse(text, style).finish(text)
}

/// The spans `chars[from..to]` become, in `style` and the styles nested in
/// it. A marker with no closer on the line shows as it is, so a lone `*` is
/// safe, and so is a name like `snake_case`.
///
/// Every run it draws is recorded in the output's map as it is drawn, and
/// `raw_at` is the byte offset of each source character, so the map falls out
/// of this one scan and no row is ever parsed twice.
fn inline(
    chars: &[char],
    raw_at: &[u32],
    from: usize,
    to: usize,
    style: Style,
    output: &mut InlineOutput,
) {
    let mut plain = String::new();
    let mut plain_at = from;
    let mut at = from;
    while at < to {
        let ch = chars[at];
        if ch == '\\' {
            match chars.get(at + 1).filter(|next| next.is_ascii_punctuation()) {
                Some(next) => {
                    // The escaped character is one atom of two source bytes:
                    // flushing first keeps it from being drawn twice.
                    flush(output, style, &mut plain, plain_at..at, raw_at);
                    output.push_node(
                        style,
                        next.to_string(),
                        NodeKind::Atom,
                        raw_at[at]..raw_at[at + 2],
                    );
                    at += 2;
                    plain_at = at;
                }
                None => {
                    push_plain(&mut plain, &mut plain_at, at, ch);
                    at += 1;
                }
            }
            continue;
        }
        // A code span's text is literal, in the code style.
        if ch == '`' {
            let size = run(chars, at, '`', to);
            match code(chars, at, size, to) {
                Some((content, next)) => {
                    flush(output, style, &mut plain, plain_at..at, raw_at);
                    let (text, unescaped) = if output.unescape_code_pipes {
                        copied_unescaping_pipes(chars, content.clone())
                    } else {
                        (copied(chars, content.clone()), false)
                    };
                    // An unescaped `\|` draws one byte where the cell wrote two:
                    // an atom, so covering it copies the escape the cell holds.
                    let kind = if unescaped {
                        NodeKind::Atom
                    } else {
                        NodeKind::Text
                    };
                    // The pad and the backticks are the container's own bytes;
                    // the content is its one child, so a copy of the content
                    // alone never re-spells the pad.
                    let drawn = output.bytes as u32;
                    output.map.wrap();
                    output.push_node(
                        Style::Code,
                        text,
                        kind,
                        raw_at[content.start]..raw_at[content.end],
                    );
                    let shown = drawn..output.bytes as u32;
                    output.map.close(shown, raw_at[at]..raw_at[next]);
                    at = next;
                    plain_at = at;
                }
                None => {
                    for _ in 0..size {
                        push_plain(&mut plain, &mut plain_at, at, '`');
                        at += 1;
                    }
                }
            }
            continue;
        }
        if ch == '*' || ch == '_' {
            let size = run(chars, at, ch, to);
            match quoted(chars, at, ch, size, to) {
                Some((content, next)) => {
                    flush(output, style, &mut plain, plain_at..at, raw_at);
                    let drawn = output.bytes as u32;
                    output.map.wrap();
                    inline(
                        chars,
                        raw_at,
                        content.start,
                        content.end,
                        emphasis(style, size),
                        output,
                    );
                    let shown = drawn..output.bytes as u32;
                    output.map.close(shown, raw_at[at]..raw_at[next]);
                    at = next;
                    plain_at = at;
                }
                None => {
                    push_plain(&mut plain, &mut plain_at, at, ch);
                    at += 1;
                }
            }
            continue;
        }
        if ch == '['
            && let Some((label, url, next)) = link(chars, at, to)
        {
            flush(output, style, &mut plain, plain_at..at, raw_at);
            let href = copied(chars, url);
            let mut rendered = InlineOutput {
                unescape_code_pipes: output.unescape_code_pipes,
                ..InlineOutput::default()
            };
            inline(chars, raw_at, label.start, label.end, style, &mut rendered);
            let label_text = rendered.line.text();

            let drawn = output.bytes as u32;
            output.map.wrap();
            let start = output.offset();
            if label_text.trim() == href {
                output.push_node(
                    Style::Link,
                    label_text,
                    NodeKind::Text,
                    raw_at[label.start]..raw_at[label.end],
                );
                let end = output.offset();
                output.links.push(Link { start, end, href });
            } else {
                for span in rendered.line.spans {
                    output.push(span.style, span.text);
                }
                output.map.splice(rendered.map, drawn);
                for mut inner in rendered.links {
                    inner.start += start;
                    inner.end += start;
                    output.links.push(inner);
                }
                let end = output.offset();
                output.links.push(Link {
                    start,
                    end,
                    href: href.clone(),
                });
                // The URL after its text is one run: a terminal shows it, and a
                // page drops the run a `Link` does not cover. It exists only
                // after parsing, so it is never written back as source.
                output.push_node(Style::Link, format!(" ({href})"), NodeKind::Synth, 0..0);
            }
            let shown = drawn..output.bytes as u32;
            output.map.close(shown, raw_at[at]..raw_at[next]);
            at = next;
            plain_at = at;
            continue;
        }
        if ch == '<'
            && let Some((url, next)) = autolink(chars, at, to)
        {
            flush(output, style, &mut plain, plain_at..at, raw_at);
            let href = copied(chars, url.clone());
            let drawn = output.bytes as u32;
            output.map.wrap();
            let start = output.offset();
            output.push_node(
                Style::Link,
                href.clone(),
                NodeKind::Text,
                raw_at[url.start]..raw_at[url.end],
            );
            let end = output.offset();
            output.links.push(Link { start, end, href });
            let shown = drawn..output.bytes as u32;
            output.map.close(shown, raw_at[at]..raw_at[next]);
            at = next;
            plain_at = at;
            continue;
        }
        push_plain(&mut plain, &mut plain_at, at, ch);
        at += 1;
    }
    flush(output, style, &mut plain, plain_at..at, raw_at);
}

/// Adds one literal character to the run of plain text, remembering the
/// source character the run started at.
fn push_plain(plain: &mut String, plain_at: &mut usize, at: usize, ch: char) {
    if plain.is_empty() {
        *plain_at = at;
    }
    plain.push(ch);
}

/// Flushes the run of plain text as one node: the bytes it draws and the
/// source characters it was written as.
fn flush(
    output: &mut InlineOutput,
    style: Style,
    plain: &mut String,
    raw: Range<usize>,
    raw_at: &[u32],
) {
    if plain.is_empty() {
        return;
    }
    let text = std::mem::take(plain);

    output.push_node(
        style,
        text,
        NodeKind::Text,
        raw_at[raw.start]..raw_at[raw.end],
    );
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
    let bold = size >= 2 || matches!(base, Style::Strong | Style::StrongEmphasis);
    let italic = size % 2 == 1 || matches!(base, Style::Emphasis | Style::StrongEmphasis);
    match (bold, italic) {
        (true, true) => Style::StrongEmphasis,
        (true, false) => Style::Strong,
        (false, true) => Style::Emphasis,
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

fn copied(chars: &[char], range: Range<usize>) -> String {
    chars[range].iter().collect()
}

/// Copies a code span inside a table cell, unescaping `\|` (an odd run of
/// backslashes before `|`) per GFM while leaving all other escapes literal.
fn copied_unescaping_pipes(chars: &[char], range: Range<usize>) -> (String, bool) {
    let slice = &chars[range];
    let mut out = String::with_capacity(slice.len());
    let mut unescaped = false;
    let mut at = 0;
    while at < slice.len() {
        if slice[at] == '\\' {
            let slashes = slice[at..].iter().take_while(|ch| **ch == '\\').count();
            if slice.get(at + slashes) == Some(&'|') && slashes % 2 == 1 {
                for _ in 0..slashes - 1 {
                    out.push('\\');
                }
                out.push('|');
                unescaped = true;
                at += slashes + 1;
                continue;
            }
            for _ in 0..slashes {
                out.push('\\');
            }
            at += slashes;
            continue;
        }
        out.push(slice[at]);
        at += 1;
    }

    (out, unescaped)
}

/// One output across recursive inline spans. Offsets count rendered UTF-8
/// bytes, never raw markers or a reconstruction/rescan of the rendered prefix.
#[derive(Default)]
struct InlineOutput {
    line: Line,
    links: Vec<Link>,
    bytes: usize,
    /// The row's drawing tree, recorded as it is drawn.
    map: MapBuilder,
    unescape_code_pipes: bool,
    /// Constant-time length updates/reads only, not delimiter-search work.
    #[cfg(test)]
    length_ops: usize,
}
impl InlineOutput {
    fn parse(text: &str, style: Style) -> Self {
        Self::parse_with(text, style, false)
    }
    fn parse_with(text: &str, style: Style, unescape_code_pipes: bool) -> Self {
        let mut output = Self {
            unescape_code_pipes,
            ..Self::default()
        };
        // A line without a marker is one plain run, as `inline` would make it.
        if text.contains(['\\', '`', '*', '_', '[', '<']) {
            let chars: Vec<char> = text.chars().collect();
            let raw_at = offsets(text);
            inline(&chars, &raw_at, 0, chars.len(), style, &mut output);
        } else if !text.is_empty() {
            output.push(style, text.to_owned());
        }
        output
    }
    /// The row's spans, its links, and where its text came from: nothing for a
    /// row that carries no marker, and nothing past the map's bound.
    fn finish(self, raw: &str) -> Inline {
        let shown = self.line.text();
        let source = self
            .map
            .finish(shown.len() as u32, raw.len() as u32)
            .map(|map| RowSource::parsed(shown, raw, map));

        Inline {
            line: self.line,
            links: self.links,
            source,
        }
    }
    fn offset(&mut self) -> usize {
        #[cfg(test)]
        {
            self.length_ops += 1;
        }
        self.bytes
    }
    /// Draws `text` and records the source bytes it was written as.
    fn push_node(&mut self, style: Style, text: String, kind: NodeKind, raw: Range<u32>) {
        let start = self.bytes as u32;
        let end = start + text.len() as u32;
        self.map.node(kind, start..end, raw);
        self.push(style, text);
    }
    /// Merges adjacent equal styles, and never revisits a preceding span. Two
    /// runs share a span only when both are chrome.
    fn push(&mut self, style: Style, text: String) {
        self.bytes += text.len();
        #[cfg(test)]
        {
            self.length_ops += 1;
        }
        match self.line.spans.last_mut() {
            Some(last) if last.joins(style, None) => last.text.push_str(&text),
            _ => self.line.spans.push(Span::of(style, text)),
        }
    }
}

/// Each character's byte offset in `text`, then its length: one walk, so the
/// positions the scan records convert to bytes once for the whole row.
fn offsets(text: &str) -> Vec<u32> {
    let mut offsets = Vec::with_capacity(text.chars().count() + 1);
    let mut at = 0;
    for ch in text.chars() {
        offsets.push(at);
        at += ch.len_utf8() as u32;
    }
    offsets.push(at);

    offsets
}

#[cfg(test)]
#[path = "markdown/tests.rs"]
mod tests;
