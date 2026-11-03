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
use crate::line::{Cell, Line, Link, Row, RowKind, Style, safe_borrowed};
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
        let (line, links) = spans_with(&safe_borrowed(&self.text), self.style);
        let mut row = Row::new(0, RowKind::Paragraph, line);
        row.links = links;
        row
    }
}

/// The block a row opened, or the one still open: a fence holds the tag it
/// opened with, and a table is open while its rows wait for the row that ends
/// it. The other kinds are what the parser read last, which tells an indented
/// row after a list item from one that is code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Block {
    #[default]
    Text,
    Fence,
    List,
    Table,
}

/// The block parser, carried from one row to the next: what waits for the row
/// that ends it, and the row a setext underline would turn into a heading.
/// A fence that never closes ends with the text block, not the session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Blocks {
    block: Block,
    /// Only the FIRST raw row waits for its possible delimiter. Every later
    /// table row streams directly to the SAME window; no retained table copy.
    table: Option<String>,
    /// The last text row, held until the next row says whether it was a
    /// heading's own row or the row under it is a rule.
    pending: Option<Pending>,
    /// The row before this one was blank: an indented row after it is code.
    blank: bool,
}

/// A record-local parser mark. Lookahead names raw source bytes, never a
/// cloned pending String or a rendered row. Only the portable replay driver
/// constructs these; they are not wire values or independently trusted input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Checkpoint {
    block: Block,
    held: Lookahead,
    blank: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookahead {
    None,
    Paragraph { start: u32, end: u32, style: Style },
    Table { start: u32, end: u32 },
}

impl Blocks {
    /// A pending paragraph/table is always the last raw line pushed. Check
    /// that association once when indexing, then retain only its source range.
    pub(crate) fn checkpoint(
        &self,
        source: &str,
        previous: Option<Range<usize>>,
    ) -> lh_core::error::Result<Checkpoint> {
        let range = |held: &str| {
            let range = previous.clone().ok_or_else(checkpoint_error)?;
            if source.get(range.clone()) != Some(held) || range.end > RAW_BYTES {
                return Err(checkpoint_error());
            }
            Ok((range.start as u32, range.end as u32))
        };
        let held = match (&self.pending, &self.table) {
            (Some(pending), None) if self.block == Block::Text => {
                let (start, end) = range(&pending.text)?;
                Lookahead::Paragraph {
                    start,
                    end,
                    style: pending.style,
                }
            }
            (None, Some(table)) if self.block == Block::Table => {
                let (start, end) = range(table)?;
                Lookahead::Table { start, end }
            }
            (None, None) => Lookahead::None,
            _ => return Err(checkpoint_error()),
        };
        Ok(Checkpoint {
            block: self.block,
            held,
            blank: self.blank,
        })
    }
    /// Restore one parser, not one owned lookahead per saved mark. Byte seams
    /// must be complete raw UTF-8 lines immediately preceding `next`.
    pub(crate) fn restore(
        source: &str,
        mark: Checkpoint,
        next: usize,
    ) -> lh_core::error::Result<Self> {
        if source.len() > RAW_BYTES
            || next > source.len() + 1
            || (next != 0
                && next <= source.len()
                && source.as_bytes().get(next - 1) != Some(&b'\n'))
        {
            return Err(checkpoint_error());
        }
        let raw = |start: u32, end: u32| {
            let (start, end) = (start as usize, end as usize);
            let text = source.get(start..end).ok_or_else(checkpoint_error)?;
            if end.checked_add(1) != Some(next)
                || (start != 0 && source.as_bytes().get(start - 1) != Some(&b'\n'))
                || (end != source.len() && source.as_bytes().get(end) != Some(&b'\n'))
                || text.contains('\n')
            {
                return Err(checkpoint_error());
            }
            Ok(text.to_owned())
        };
        let (pending, table) = match mark.held {
            Lookahead::None => (None, None),
            Lookahead::Paragraph { start, end, style } if mark.block == Block::Text => (
                Some(Pending {
                    text: raw(start, end)?,
                    style,
                }),
                None,
            ),
            Lookahead::Table { start, end } if mark.block == Block::Table => {
                (None, Some(raw(start, end)?))
            }
            _ => return Err(checkpoint_error()),
        };
        Ok(Self {
            block: mark.block,
            table,
            pending,
            blank: mark.blank,
        })
    }
    /// A fence is open: every row until its close is code.
    pub fn fenced(&self) -> bool {
        matches!(self.block, Block::Fence)
    }
    /// The rows `text` adds to the transcript: none while a fence or a table
    /// is open, one for most rows, and one per table row when the table ends.
    /// The last text row stays pending, so an underline can turn it into a
    /// heading; `pending` and `flush` cover it. The rows carry no id: the
    /// transcript numbers them as it appends them.
    pub fn push(&mut self, raw: &str, style: Style) -> lh_core::error::Result<Vec<Row>> {
        if raw.len() > RAW_BYTES {
            return Err(lh_core::error::Error::new("ProjectionLimit"));
        }
        let shown = safe_borrowed(raw);
        let text = shown.as_ref();
        let mut rows = Vec::new();
        if text.trim().is_empty() && !self.fenced() {
            // A blank row ends a table and a paragraph.
            rows.extend(self.close());
            self.blank = true;
            return Ok(rows);
        }
        // Inside a fence every row is code, in the foreground color and
        // shown as written, blank rows and their spaces too, until the row
        // that closes it: its tag is the fence's own and shows once.
        if let Block::Fence = self.block {
            self.blank = false;
            let (kind, line) = match fence(text) {
                Some(_) => {
                    self.block = Block::Text;
                    (RowKind::FenceClose, fence_row(text))
                }
                None => (RowKind::FenceBody, Line::raw(Style::Plain, text.to_owned())),
            };
            rows.push(row(kind, line));
            return Ok(rows);
        }
        // A row that opens a fence, carrying the tag the model wrote.
        if let Some(tag) = fence(text) {
            rows.extend(self.close());
            rows.push(row(RowKind::FenceOpen { lang: tag }, fence_row(text)));
            self.block = Block::Fence;
            self.blank = false;
            return Ok(rows);
        }
        // Only first-row header recognition needs lookahead. Column layout
        // belongs to grid/document over the resident rows, not a table cache.
        if let Block::Table = self.block {
            if pipe(text) {
                if let Some(first) = self.table.take() {
                    let delimiter = cells(text).all(dashed);
                    rows.push(table_row(&first, delimiter));
                    if !delimiter {
                        rows.push(table_row(raw, false));
                    }
                } else {
                    rows.push(table_row(raw, false));
                }
                self.blank = false;
                return Ok(rows);
            }
            rows.extend(self.close());
        }
        if pipe(text) {
            rows.extend(self.close());
            self.table = Some(raw.to_owned());
            self.block = Block::Table;
            self.blank = false;
            return Ok(rows);
        }
        // An underline turns the row above it into a heading, and is consumed.
        if let Some(held) = self.pending.as_ref().filter(|_| underline(text)) {
            let held = held.row();
            let mut heading = row(
                RowKind::Heading { level: 1 },
                Line::raw(Style::Accent, held.line.text()),
            );
            heading.links = held.links;
            self.pending = None;
            self.block = Block::Text;
            self.blank = false;
            return Ok(vec![heading]);
        }
        if rule(text) {
            rows.extend(self.pending.take().map(|held| held.row()));
            rows.push(row(RowKind::Rule, Line::raw(Style::Accent, String::new())));
            self.block = Block::Text;
            self.blank = false;
            return Ok(rows);
        }
        if let Some((indent, marker, content)) = list(text) {
            rows.extend(self.pending.take().map(|held| held.row()));
            let ordered = marker.as_bytes()[0].is_ascii_digit();
            let (shown, links) = spans_with(content, style);
            let mut line = Line(Vec::new());
            line.0.extend(shown.0);
            let mut held = row(
                RowKind::List {
                    depth: (indent / 2) as u8,
                    ordered,
                    marker: marker.to_owned(),
                },
                line,
            );
            held.links = links;
            rows.push(held);
            self.block = Block::List;
            self.blank = false;
            return Ok(rows);
        }
        if let Some(content) = quote(text) {
            rows.extend(self.pending.take().map(|held| held.row()));
            let (shown, links) = spans_with(content, Style::Secondary);
            let mut held = row(RowKind::Quote, shown);
            held.links = links;
            rows.push(held);
            self.block = Block::Text;
            self.blank = false;
            return Ok(rows);
        }
        // Four spaces after a blank row, where no list item came before it.
        if self.blank && !matches!(self.block, Block::List) && text.starts_with("    ") {
            rows.push(row(
                RowKind::FenceBody,
                Line::raw(Style::Secondary, text.to_owned()),
            ));
            self.block = Block::Text;
            self.blank = false;
            return Ok(rows);
        }
        if let Some(rest) = heading(text) {
            rows.extend(self.pending.take().map(|held| held.row()));
            self.block = Block::Text;
            self.blank = false;
            let hashes = text.len() - rest.len();
            if rest.trim().is_empty() {
                return Ok(rows);
            }
            // The whole row is the heading, not only its `#`s: its own
            // markup is parsed over the accent.
            let (line, links) = spans_with(text, Style::Accent);
            let mut held = row(
                RowKind::Heading {
                    level: hashes as u8,
                },
                line,
            );
            held.links = links;
            rows.push(held);
            return Ok(rows);
        }
        // A text row waits: the next row may be the underline that makes it a
        // heading.
        rows.extend(self.pending.take().map(|held| held.row()));
        self.block = Block::Text;
        self.blank = false;
        if !raw.is_empty() {
            self.pending = Some(Pending {
                text: raw.to_owned(),
                style,
            });
        }
        Ok(rows)
    }
    /// The last row the parser read, still waiting for the row that would
    /// turn it into a heading.
    pub fn pending(&self) -> Option<Row> {
        self.pending
            .as_ref()
            .map(Pending::row)
            .or_else(|| self.table.as_ref().map(|raw| table_row(raw, false)))
    }
    pub fn retained_bytes(&self) -> usize {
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
    /// The rows a block's end adds: the table's, then the pending text row.
    fn close(&mut self) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Some(first) = self.table.take() {
            rows.push(table_row(&first, false));
        }
        rows.extend(self.pending.take().map(|held| held.row()));
        if matches!(self.block, Block::Table) {
            self.block = Block::Text;
        }
        rows
    }
}

fn checkpoint_error() -> lh_core::error::Error {
    lh_core::error::Error::new("ProjectionChanged")
}

/// A row the parser built, before the transcript gives it an id.
fn row(kind: RowKind, line: Line) -> Row {
    Row::new(0, kind, line)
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

/// A table's rows as table rows: the delimiter row is consumed, the header
/// row is bold, and each cell keeps its own inline styles. The grid boxes
/// them; a page lays them out as a `<table>`. Narrow fallback uses these SAME
/// cell spans, independent of storage fragmentation; no raw-line duplicate.
fn table_row(raw: &str, header: bool) -> Row {
    let shown = safe_borrowed(raw);
    let style = if header { Style::Bold } else { Style::Plain };
    let parsed = cells(&shown)
        .enumerate()
        .map(|(column, cell)| {
            let (line, links) = spans(cell, style);
            Cell {
                column,
                links,
                ..Cell::from(line)
            }
        })
        .collect();
    Row::new(
        0,
        RowKind::Table {
            header,
            cells: parsed,
        },
        Line(Vec::new()),
    )
}

/// Borrow cell slices while parsing; a punctuation-dense table never makes a
/// second vector of every cell string before creating its bounded row pieces.
fn cells(row: &str) -> impl Iterator<Item = &str> {
    let row = row.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = row.strip_suffix('|').unwrap_or(row);
    row.split('|').map(str::trim)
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
fn spans(text: &str, style: Style) -> (Line, Vec<Link>) {
    spans_with(text, style)
}

/// `spans`, and the links it found: the byte ranges of the line's text that
/// cover each label.
fn spans_with(text: &str, style: Style) -> (Line, Vec<Link>) {
    let output = InlineOutput::parse(text, style);
    (output.line, output.links)
}

/// The spans `chars[from..to]` become, in `style` and the styles nested in
/// it. A marker with no closer on the line shows as it is, so a lone `*` is
/// safe, and so is a name like `snake_case`.
fn inline(chars: &[char], from: usize, to: usize, style: Style, output: &mut InlineOutput) {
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
        // A code span's text is literal, in the code style.
        if ch == '`' {
            let size = run(chars, at, '`', to);
            match code(chars, at, size, to) {
                Some((content, next)) => {
                    output.take(style, &mut plain);
                    output.push(Style::Code, copied(chars, content));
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
                    output.take(style, &mut plain);
                    inline(
                        chars,
                        content.start,
                        content.end,
                        emphasis(style, size),
                        output,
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
            output.take(style, &mut plain);
            let start = output.offset();
            inline(chars, label.start, label.end, style, output);
            let end = output.offset();
            output.links.push(Link {
                start,
                end,
                href: copied(chars, url.clone()),
                target: None,
            });
            // The URL after its text is one run: a terminal shows it, and a
            // page drops the run a `Link` does not cover.
            output.push(Style::Link, format!(" ({})", copied(chars, url)));
            at = next;
            continue;
        }
        // `<url>` is its own text and its own link.
        if ch == '<'
            && let Some((url, next)) = autolink(chars, at, to)
        {
            output.take(style, &mut plain);
            let start = output.offset();
            let href = copied(chars, url.clone());
            output.push(Style::Link, href.clone());
            let end = output.offset();
            output.links.push(Link {
                start,
                end,
                href,
                target: None,
            });
            at = next;
            continue;
        }
        plain.push(ch);
        at += 1;
    }
    output.take(style, &mut plain);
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

/// One output across recursive inline spans. Offsets count rendered UTF-8
/// bytes, never raw markers or a reconstruction/rescan of the rendered prefix.
struct InlineOutput {
    line: Line,
    links: Vec<Link>,
    bytes: usize,
    /// Constant-time length updates/reads only, not delimiter-search work.
    #[cfg(test)]
    length_ops: usize,
}
impl InlineOutput {
    fn parse(text: &str, style: Style) -> Self {
        let mut output = Self {
            line: Line(Vec::new()),
            links: Vec::new(),
            bytes: 0,
            #[cfg(test)]
            length_ops: 0,
        };
        // A line without a marker is one plain run, as `inline` would make it.
        if text.contains(['\\', '`', '*', '_', '[', '<']) {
            let chars: Vec<char> = text.chars().collect();
            inline(&chars, 0, chars.len(), style, &mut output);
        } else if !text.is_empty() {
            output.push(style, text.to_owned());
        }
        output
    }
    fn offset(&mut self) -> usize {
        #[cfg(test)]
        {
            self.length_ops += 1;
        }
        self.bytes
    }
    /// Add the plain text collected so far, if any.
    fn take(&mut self, style: Style, plain: &mut String) {
        if !plain.is_empty() {
            self.push(style, std::mem::take(plain));
        }
    }
    /// Merge adjacent equal styles without revisiting any preceding span.
    fn push(&mut self, style: Style, text: String) {
        self.bytes += text.len();
        #[cfg(test)]
        {
            self.length_ops += 1;
        }
        match self.line.0.last_mut() {
            Some((last, held)) if *last == style => held.push_str(&text),
            _ => self.line.0.push((style, text)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{DASH, PIPE};
    use crate::width::{char_columns, columns};
    use Style as S;

    /// The width a block is laid out for here: a table's columns, and a rule.
    const WIDE: usize = 80;

    /// Every block row the lines of `text` become, with the held row flushed.
    fn blocks_of(text: &str) -> Vec<Row> {
        let mut blocks = Blocks::default();
        let mut rows = Vec::new();
        for line in text.split('\n') {
            rows.extend(blocks.push(line, Style::Plain).unwrap());
        }
        rows.extend(blocks.flush());
        rows
    }

    /// Every row a text of several rows becomes, block state and all.
    fn all(text: &str) -> Vec<Line> {
        all_at(text, WIDE)
    }

    /// `all`, for a screen `width` columns wide.
    fn all_at(text: &str, width: usize) -> Vec<Line> {
        crate::grid::rows(&blocks_of(text), width)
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

    /// Owned spans from borrowed (style, text) pairs.
    fn owned(spans: &[(Style, &str)]) -> Vec<(Style, String)> {
        spans.iter().map(|(s, t)| (*s, t.to_string())).collect()
    }

    fn link(start: usize, end: usize, href: &str) -> Link {
        let href = href.into();
        Link {
            start,
            end,
            href,
            target: None,
        }
    }

    #[test]
    fn blank_lines_inside_a_fence_are_kept_as_written() {
        let rows = blocks_of("```\na\n\n\nb\n```");
        let body = |row: &Row| matches!(row.kind, RowKind::FenceBody);
        let shown = texts(&crate::grid::rows(&rows, WIDE));
        assert_eq!(rows.len(), 6, "{shown:?}");
        assert!(matches!(rows[0].kind, RowKind::FenceOpen { .. }));
        assert!(rows[1..5].iter().all(body), "a, two blanks and b");
        assert_eq!(rows[2].text(), "");
        assert!(matches!(rows[5].kind, RowKind::FenceClose));
    }

    #[test]
    fn inline_markup_styles_its_text_and_drops_its_markers() {
        let cases: &[(&str, &[(Style, &str)])] = &[
            // Markers go and their text takes the style they pick.
            (
                "a **bold** *italic* `code` end",
                &[
                    (S::Plain, "a "),
                    (S::Bold, "bold"),
                    (S::Plain, " "),
                    (S::Italic, "italic"),
                    (S::Plain, " "),
                    (S::Code, "code"),
                    (S::Plain, " end"),
                ],
            ),
            (
                "__bold__ _italic_",
                &[(S::Bold, "bold"), (S::Plain, " "), (S::Italic, "italic")],
            ),
            // Emphasis nests, and bold and italic combine.
            ("***both***", &[(S::BoldItalic, "both")]),
            (
                "**bold _italic_ inside**",
                &[
                    (S::Bold, "bold "),
                    (S::BoldItalic, "italic"),
                    (S::Bold, " inside"),
                ],
            ),
            (
                "_italic **bold** inside_",
                &[
                    (S::Italic, "italic "),
                    (S::BoldItalic, "bold"),
                    (S::Italic, " inside"),
                ],
            ),
            // The same marker twice over is still the style it names.
            ("**a __b__ c**", &[(S::Bold, "a b c")]),
            // A backslash makes punctuation text, and before a letter is itself.
            ("\\*not italic\\*", &[(S::Plain, "*not italic*")]),
            ("a \\\\ b", &[(S::Plain, "a \\ b")]),
            ("\\`not code\\`", &[(S::Plain, "`not code`")]),
            ("\\d and \\n", &[(S::Plain, "\\d and \\n")]),
            // A heading keeps its hashes; its own markup is parsed over the
            // accent the row carries; a tag is text.
            ("## Notes", &[(S::Accent, "## Notes")]),
            ("## a **b**", &[(S::Accent, "## a "), (S::Bold, "b")]),
            ("#notes", &[(S::Plain, "#notes")]),
            ("####### seven", &[(S::Plain, "####### seven")]),
            // Code spans match their own run of backticks; one space at each
            // end goes, so the padding for nested ticks reads as the code does.
            ("``a `tick` inside``", &[(S::Code, "a `tick` inside")]),
            ("`` spaced ``", &[(S::Code, "spaced")]),
            ("`a`", &[(S::Code, "a")]),
            // A link shows its text then its url, and marks the url a link.
            (
                "[the spec](https://spec.commonmark.org)",
                &[
                    (S::Plain, "the spec"),
                    (S::Link, " (https://spec.commonmark.org)"),
                ],
            ),
            (
                "<https://commonmark.org>",
                &[(S::Link, "https://commonmark.org")],
            ),
            // A label keeps its own emphasis, and the row still reads as text.
            ("**[a](u)**", &[(S::Bold, "a"), (S::Link, " (u)")]),
        ];
        for (source, expected) in cases {
            assert_eq!(spans(source), owned(expected), "{source}");
        }
        // Nothing left to show: no row appears.
        assert!(all("# ").is_empty());
    }

    #[test]
    fn rendered_text_is_the_source_without_its_markers_and_nothing_added() {
        for (source, copy) in [
            (
                "**a** and _b_ with `c` and 2 * 3",
                "a and b with c and 2 * 3",
            ),
            ("# Title", "# Title"),
            ("*one* __two__", "one two"),
            ("***both***", "both"),
            ("\\*star\\*", "*star*"),
            ("[spec](https://x)", "spec (https://x)"),
            ("[a](u)", "a (u)"),
            ("plain", "plain"),
            // An escaped closer does not close: the markers stay as they are.
            ("*a\\* b", "*a* b"),
        ] {
            assert_eq!(rendered(source).text(), copy, "{source}");
        }
        // Unmatched, intraword or malformed markers and links stay as written.
        for text in [
            "2 * 3 * 4",
            "snake_case_name",
            "a `lone backtick",
            "**",
            "* a * b",
            "list * item",
            "a __ b __ c",
            "<https://a b>",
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
    }

    #[test]
    fn link_ranges_count_literal_utf8_through_nesting_escapes_code_and_autolinks() {
        // The range covers the label alone: a page drops what no range covers.
        let (line, links) = spans_with("[the spec](https://spec.commonmark.org)", Style::Plain);
        assert_eq!(links, [link(0, 8, "https://spec.commonmark.org")]);
        assert_eq!(line.text(), "the spec (https://spec.commonmark.org)");
        let source = r"é **[中 _x_](u)** \* `😀` <https://例.test> [\*é `中` **x**](v)";
        let (line, links) = spans_with(source, Style::Plain);
        let expected = [
            (S::Plain, "é "),
            (S::Bold, "中 "),
            (S::BoldItalic, "x"),
            (S::Link, " (u)"),
            (S::Plain, " * "),
            (S::Code, "😀"),
            (S::Plain, " "),
            (S::Link, "https://例.test"),
            (S::Plain, " *é "),
            (S::Code, "中"),
            (S::Plain, " "),
            (S::Bold, "x"),
            (S::Link, " (v)"),
        ];
        assert_eq!(line.0, owned(&expected));
        assert_eq!(line.text(), "é 中 x (u) * 😀 https://例.test *é 中 x (v)");
        let expected = [
            link(3, 8, "u"),
            link(20, 36, "https://例.test"),
            link(37, 46, "v"),
        ];
        assert_eq!(links, expected);
    }

    #[test]
    fn lawful_many_links_use_constant_time_length_accounting_and_literal_offsets() {
        const LINKS: usize = 10_000;
        for (raw, rendered, href, stride, label_bytes, operations) in [
            ("[a](u)", "a (u)", "u", 5, 1, 4),
            ("<ab:u>", "ab:u", "ab:u", 4, 4, 3),
        ] {
            let source = raw.repeat(LINKS);
            assert_eq!(source.len(), 60_000);
            assert!(source.len() <= RAW_BYTES);
            let output = InlineOutput::parse(&source, Style::Plain);
            assert_eq!(output.line.text(), rendered.repeat(LINKS));
            assert_eq!(output.bytes, stride * LINKS);
            // Counts the actual O(1) length updates and offset reads. It does
            // not count or establish a bound on delimiter-search work.
            assert_eq!(output.length_ops, operations * LINKS);
            assert_eq!(output.links.len(), LINKS);
            for (ordinal, got) in output.links.iter().enumerate() {
                let start = ordinal * stride;
                assert_eq!(*got, link(start, start + label_bytes, href));
            }
            if raw == "[a](u)" {
                assert_eq!(output.line.0.len(), 2 * LINKS);
                for pair in output.line.0.as_chunks::<2>().0 {
                    assert_eq!(pair[..], owned(&[(S::Plain, "a"), (S::Link, " (u)")]));
                }
            } else {
                assert_eq!(output.line.0, [(Style::Link, "ab:u".repeat(LINKS))]);
            }
        }
    }

    #[test]
    fn a_fence_keeps_its_rows_and_its_tag_one_to_one() {
        let mut blocks = Blocks::default();
        // The opening row keeps the tag the model wrote, frame apart.
        let open = blocks.push("```json", Style::Plain).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, RowKind::FenceOpen { lang: 3..7 });
        assert_eq!(
            open[0].line,
            Line::raw(Style::Secondary, "```".into()).and(Style::Plain, "json".into())
        );
        // Its content is shown as written, unparsed.
        let body = blocks.push("let x = **raw**; `y`", Style::Plain).unwrap();
        assert_eq!(body[0].kind, RowKind::FenceBody);
        assert_eq!(
            body[0].line,
            Line::raw(Style::Plain, "let x = **raw**; `y`".into())
        );
        let close = blocks.push("```", Style::Plain).unwrap();
        assert_eq!(close[0].kind, RowKind::FenceClose);
        assert_eq!(close[0].line, Line::raw(Style::Secondary, "```".into()));
        // The fence holds nothing after its closing row.
        assert!(blocks.pending().is_none());
        assert_eq!(blocks.push("plain **text**", Style::Plain).unwrap(), []);
        let held = blocks.flush();
        assert_eq!(held[0].kind, RowKind::Paragraph);
        assert_eq!(
            held[0].line,
            Line::raw(Style::Plain, "plain ".into()).and(Style::Bold, "text".into())
        );
    }

    #[test]
    fn a_fence_left_open_ends_with_the_text_block() {
        let mut blocks = Blocks::default();
        blocks.push("```", Style::Plain).unwrap();
        blocks.push("still code", Style::Plain).unwrap();
        assert!(blocks.flush().is_empty(), "nothing is added for a fence");
        // The next block starts as text, not code.
        let pushed = blocks.push("plain", Style::Plain).unwrap();
        assert_eq!(pushed, [], "text waits for the row that would head it");
        let held = blocks.flush();
        assert_eq!(held[0].line, Line::raw(Style::Plain, "plain".into()));
    }

    #[test]
    fn bullets_and_quotes_keep_their_markers_and_indent() {
        let line = rendered("- one **two**");
        assert_eq!(line.text(), "- one two");
        assert_eq!(line.0[0], (Style::Accent, "-".into()));
        assert!(line.0.contains(&(Style::Bold, "two".into())));
        // The nested span after the marker keeps its own style.
        assert_eq!(rendered("- `a`").0[2], (Style::Code, "a".into()));
        // A quote is indented and secondary.
        let quote = rendered("> a").0;
        assert!(quote.iter().all(|(style, _)| *style == Style::Secondary));
        for (source, text) in [
            // Two columns per level, and the marker sits after them.
            ("  - two", "  - two"),
            ("   - three", "  - three"),
            ("10. ten", "10. ten"),
            ("3) three", "3) three"),
            // A number, or a marker with no space after it, is text.
            ("-3 below zero", "-3 below zero"),
            ("*", "*"),
            ("> quoted **bold**", "  quoted bold"),
            (">a", "  a"),
            (">", "  "),
        ] {
            assert_eq!(rendered(source).text(), text, "{source}");
        }
    }

    #[test]
    fn a_rule_is_one_row_as_wide_as_the_screen_it_is_drawn_on() {
        for mark in ["---", "***", "___"] {
            for width in [WIDE, 20] {
                let rule = "\u{2500}".repeat(width);
                assert_eq!(all_at(mark, width), [Line::raw(Style::Accent, rule)]);
            }
        }
        assert_eq!(
            rendered("- - -").text(),
            "- - -",
            "spaces between the marks are text"
        );
        assert_eq!(rendered("--").text(), "--", "two are not a rule");
    }

    #[test]
    fn a_heading_links_range_counts_the_hashes_it_keeps() {
        // An underline lifts the row above it and keeps the links it carried.
        for (source, label) in [
            ("## [docs](https://example.test)", "docs"),
            ("[docs](https://example.test)\n---", "docs"),
        ] {
            let rows = blocks_of(source);
            let held = (rows.iter())
                .find(|row| matches!(row.kind, RowKind::Heading { .. }))
                .expect("a heading");
            let link = held.links.first().expect("a link");
            assert_eq!(&held.line.text()[link.start..link.end], label, "{source}");
        }
    }

    #[test]
    fn an_underline_turns_the_row_above_it_into_a_heading() {
        assert_eq!(
            all("Title\n==="),
            [Line::raw(Style::Accent, "Title".into())]
        );
        // Under a setext heading the row is consumed; alone, `---` is a rule.
        assert_eq!(texts(&all("Sub\n---")), ["Sub"]);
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
        PIPE == ch || "┌┬┐├┼┤└┴┘".contains(ch)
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
        let boxed = [
            "┌────┬──────┐",
            "│ a  │ bbbb │",
            "├────┼──────┤",
            "│ cc │ d    │",
            "└────┴──────┘",
        ];
        assert_eq!(texts(&rows), boxed);
        // The header is bold, and the box itself stays plain.
        assert_eq!(rows[0].0, [(Style::Plain, boxed[0].into())]);
        assert!(rows[1].0.contains(&(Style::Bold, "a".into())));
        assert_eq!(rows[2].0, [(Style::Plain, boxed[2].into())]);
        assert!(rows[3].0.contains(&(Style::Plain, "cc".into())));
        // A block of pipes with no delimiter row is still laid out in the
        // box, but its first row is no header: none of it is bold.
        let rows = all("| a | b |\n| c | d |");
        assert_eq!(
            texts(&rows),
            [
                "┌───┬───┐",
                "│ a │ b │",
                "├───┼───┤",
                "│ c │ d │",
                "└───┴───┘"
            ]
        );
        let plain = rows[1].0.iter().all(|(style, _)| *style == Style::Plain);
        assert!(plain, "no header, so nothing is bold");
    }

    #[test]
    fn a_rule_sets_every_table_row_apart_from_the_next() {
        // Three rows, so two rules inside the box: the header's, and the one
        // between the two body rows.
        let rows = all("| a | b |\n|---|---|\n| c | d |\n| e | f |");
        let rule = "├───┼───┤";
        let boxed = [
            "┌───┬───┐",
            "│ a │ b │",
            rule,
            "│ c │ d │",
            rule,
            "│ e │ f │",
            "└───┴───┘",
        ];
        assert_eq!(texts(&rows), boxed);
        // The rule is plain and as wide as the rows it parts.
        assert_eq!(rows[4].0, [(Style::Plain, rule.into())]);
        // A row that wraps is parted from the next after its last row, not
        // between the rows it takes.
        let rows = all_at("| a | b |\n|---|---|\n| c | one two three |\n| d | e |", 14);
        let shown = texts(&rows);
        // The top, the header, the rule under it, the three rows the wrapped
        // row takes, the rule after them, the last row, and the bottom.
        assert_eq!(shown.len(), 9, "{shown:?}");
        let rules = shown.iter().filter(|row| is_rule(row)).count();
        assert_eq!(rules, 4, "{shown:?}");
        assert_eq!(row_cells(&shown[4]), ["", "two"]);
    }

    #[test]
    fn a_cell_wider_than_its_column_wraps_inside_it_and_keeps_every_word() {
        let rows = all_at("| a | b |\n|---|---|\n| c | one two three four |", 20);
        let shown = texts(&rows);
        // Every row is the same width, with its pipes in the same columns.
        let same =
            |row: &String| columns(row) == columns(&shown[0]) && marks(row) == marks(&shown[0]);
        assert!(shown.iter().all(same), "{shown:?}");
        assert!(columns(&shown[0]) <= 20, "{shown:?}");
        // The top, the header, the rule, the rows the one body row takes, and
        // the bottom: the cell's words in order, none of them cut.
        assert_eq!(row_cells(&shown[1]), ["a", "b"]);
        assert!(is_rule(&shown[2]) && shown[2].contains('┼'), "{shown:?}");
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
        assert_eq!(texts(&rows)[1], "│ a  │ b │");
        // A narrower screen keeps the rows inside it, wrapping the cells.
        let long = "y".repeat(200);
        let rows = all_at(&format!("| a | b |\n|-|-|\n| short | {long} |"), 40);
        let shown = texts(&rows);
        assert!(shown.iter().all(|row| columns(row) <= 40), "{shown:?}");
        let wrapped = shown.iter().filter(|row| row.contains('y')).count();
        assert_eq!(wrapped, 8, "{shown:?}");
        let ys: usize = shown.iter().map(|row| row.matches('y').count()).sum();
        assert_eq!(ys, 200, "no cell text goes");
        assert!(shown[3].starts_with("│ short │ yyy"), "{shown:?}");
        // Twenty columns leave no room for a cell at all, so the rows show as
        // they were written: the cells stay in order; only the spaces its
        // rows broke at are gone.
        let wide = format!("|{}", " x |".repeat(20));
        let shown = texts(&all(&wide));
        let squeezed = |text: &str| text.split_whitespace().collect::<String>();
        assert_eq!(squeezed(&shown.concat()), squeezed(&wide), "{shown:?}");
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
    fn a_giant_first_cell_keeps_raw_lookahead_then_streams_the_header_and_body() {
        let raw = format!("|{}|", "\u{1b}".repeat(RAW_BYTES - 32));
        let mut blocks = Blocks::default();
        assert!(blocks.push(&raw, Style::Plain).unwrap().is_empty());
        assert!(blocks.retained_bytes() <= RAW_BYTES);
        let header = blocks.push("|---|", Style::Plain).unwrap();
        assert_eq!(header.len(), 1);
        assert!(
            matches!(&header[0].kind, RowKind::Table { header: true, cells } if cells.len() == 1)
        );
        let retained = blocks.retained_bytes();
        assert_eq!(retained, 0, "no whole rendered giant cell at rest");
        for _ in 0..300 {
            let rows = blocks.push("|literal cell|", Style::Plain).unwrap();
            assert_eq!(
                rows.len(),
                1,
                "every table row streams into the same bounded window"
            );
            assert_eq!(blocks.retained_bytes(), 0);
        }
        assert!(blocks.flush().is_empty());
    }

    #[test]
    fn parser_refuses_invalid_oversize_before_changing_accepted_raw_lookahead() {
        let mut blocks = Blocks::default();
        blocks.push("**accepted**", Style::Plain).unwrap();
        let retained = blocks.retained_bytes();
        let refused = blocks.push(&"x".repeat(RAW_BYTES + 1), Style::Plain);
        assert_eq!(refused.unwrap_err().name(), "ProjectionLimit");
        assert_eq!(blocks.retained_bytes(), retained);
        assert_eq!(blocks.flush()[0].text(), "accepted");
    }

    /// Pushes `held` lines of `source`, marks them, and restores a parser
    /// that resumes at byte `resume`.
    fn restored(
        source: &str,
        held: &[(&str, Style)],
        range: Range<usize>,
        resume: usize,
    ) -> Blocks {
        let mut blocks = Blocks::default();
        for (line, style) in held {
            blocks.push(line, *style).unwrap();
        }
        let mark = blocks.checkpoint(source, Some(range)).unwrap();
        Blocks::restore(source, mark, resume).unwrap()
    }

    #[test]
    fn marks_restore_literal_pending_style_table_fence_and_list_state() {
        let mut restored_ = restored("é\nend", &[("é", S::Secondary)], 0..2, 3);
        let row = restored_.push("end", Style::Plain).unwrap().remove(0);
        assert_eq!(row.line.0, [(Style::Secondary, "é".into())]);
        assert_eq!(restored_.flush()[0].line.0, [(Style::Plain, "end".into())]);

        let first = "|甲|乙|";
        let source = format!("{first}\n|---|---|");
        let mut table = restored(
            &source,
            &[(first, S::Plain)],
            0..first.len(),
            first.len() + 1,
        );
        let rows = table.push("|---|---|", Style::Plain).unwrap();
        assert_eq!(rows.len(), 1);
        let RowKind::Table { header, cells } = &rows[0].kind else {
            panic!("table header")
        };
        assert!(*header);
        assert_eq!(cells[0].line.0, [(Style::Bold, "甲".into())]);
        assert_eq!(cells[1].line.0, [(Style::Bold, "乙".into())]);

        let mut fence = restored("```rs\n**中**\n```", &[("```rs", S::Plain)], 0..5, 6);
        let rows = fence.push("**中**", Style::Plain).unwrap();
        assert_eq!(rows[0].kind, RowKind::FenceBody);
        assert_eq!(rows[0].line.0, [(Style::Plain, "**中**".into())]);
        assert_eq!(
            fence.push("```", Style::Plain).unwrap()[0].kind,
            RowKind::FenceClose
        );

        let source = "- item\n\n    **raw**";
        let mut list = restored(source, &[("- item", S::Plain), ("", S::Plain)], 7..7, 8);
        list.push("    **raw**", Style::Plain).unwrap();
        let rows = list.flush();
        assert_eq!(rows[0].kind, RowKind::Paragraph);
        assert_eq!(
            rows[0].line.0,
            owned(&[(S::Plain, "    "), (S::Bold, "raw")])
        );
    }

    #[test]
    fn malformed_internal_marks_are_refused_without_slicing_panics() {
        let mut blocks = Blocks::default();
        blocks.push("é", Style::Plain).unwrap();
        assert!(blocks.checkpoint("é\n", Some(0..1)).is_err());
        let mark = blocks.checkpoint("é\n", Some(0..2)).unwrap();
        assert!(Blocks::restore("é\n", mark, 1).is_err());
        assert!(Blocks::restore("é\n", mark, usize::MAX).is_err());
        let paragraph = |start, end| Lookahead::Paragraph {
            start,
            end,
            style: Style::Plain,
        };
        for bad in [
            Checkpoint {
                held: paragraph(1, 2),
                ..mark
            },
            Checkpoint {
                block: Block::Fence,
                ..mark
            },
            Checkpoint {
                held: paragraph(0, u32::MAX),
                ..mark
            },
        ] {
            assert!(Blocks::restore("é\n", bad, 3).is_err());
        }
        let size = std::mem::size_of_val(&mark);
        assert!(size <= 64, "no cloned raw lookahead in a mark");
    }
}
