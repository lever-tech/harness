//! Width-bounded leaf rendering and recorded turn facts.
use super::{Env, calendar, table};
use lh_client::{
    history::{Edited, End, Refused, Turn},
    record::{Done, EditKind, Outcome, Standing},
};
use lh_core::{
    media::Media,
    record::Failure,
    usage::{Billing, Rate},
};
use lh_front::{
    Line,
    line::{Cell, Row, RowKind, Span, Style, tokens},
    markdown::Blocks,
    source::{Place, RowSource},
    width::columns,
};
use std::sync::Arc;

/// Wrap escaped spans and enforce the bound even for an overwide grapheme.
pub(super) fn wrap(line: &Line, width: usize) -> Vec<Line> {
    line.wrap(width)
        .into_iter()
        .map(|line| line.clip(width))
        .collect()
}

/// Whether the row draws text of its own: the name of a row that draws
/// nothing takes no columns, so it is no text at all.
fn says(line: &Line) -> bool {
    line.spans
        .iter()
        .any(|span| span.slot.is_some() && !span.text.is_empty())
}

/// Wrap a row to `width`, keeping whole a row whose own text draws nothing.
///
/// Clipping folds away an empty span, and an empty span is how a row that
/// draws nothing is still named: a blank line inside a fence, a quoted blank
/// line, a marker with no words after it. A copy reaches them by that name
/// and keeps the line it stands for.
fn keep(line: Line, width: usize) -> Vec<Line> {
    match says(&line) {
        true => wrap(&line, width),
        false => vec![line],
    }
}

/// The same for a row that wraps under a hanging indent, as a list item does.
fn keep_indent(line: Line, width: usize, hang: usize) -> Vec<Line> {
    match says(&line) {
        true => line
            .wrap_indent(width, hang)
            .into_iter()
            .map(|line| line.clip(width))
            .collect(),
        false => vec![line],
    }
}

/// The name the next logical row of one block part takes. Every producer of
/// that part is handed the same counter, so no two rows of one `(key, part)`
/// ever share a name, however many of them a block is made of.
pub(super) fn take(next: &mut u32) -> u32 {
    let at = *next;
    *next += 1;

    at
}

/// Preserve source line breaks, escaping control bytes before wrapping. Each
/// source line is one logical row, named in reading order.
pub(super) fn text(text: &str, style: Style, width: usize, next: &mut u32) -> Vec<Line> {
    if text.is_empty() {
        return Vec::new();
    }

    text.split('\n')
        .flat_map(|raw| {
            let line = named(Line::new(style, raw), None, next).1;
            // A blank source line draws nothing, and clipping it would drop
            // the name a copy finds it by: it keeps the row it is.
            match line.text().is_empty() {
                true => vec![line],
                false => wrap(&line, width),
            }
        })
        .collect()
}

/// What a person wrote, standing on the ground a message of theirs has.
pub(super) fn words(written: &str, width: usize, next: &mut u32) -> Vec<Line> {
    text(written, Style::Prompt, width, next)
        .into_iter()
        .map(|line| line.on(Some(Style::Paper)))
        .collect()
}

/// Render markdown through the front's parser, without a second view model.
pub(super) fn markdown(text: &str, width: usize, next: &mut u32) -> Vec<Line> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut parser = Blocks::default();
    let mut layout = Markdown {
        lines: Vec::new(),
        cells: Vec::new(),
        width,
        next,
    };

    for raw in text.split('\n') {
        let blank = raw.trim().is_empty() && !parser.fenced();
        match parser.push(raw, Style::Text) {
            Ok(rows) => layout.add(rows),
            Err(_) => {
                layout.add(parser.flush());
                layout.flush();
                let Markdown {
                    lines, width, next, ..
                } = &mut layout;
                lines.extend(self::text(raw, Style::Text, *width, next));
            }
        }
        if blank {
            layout.flush();
            let line = layout.blank();
            layout.lines.push(line);
        }
    }

    layout.add(parser.flush());
    layout.flush();
    layout.lines
}

struct Markdown<'a> {
    lines: Vec<Line>,
    cells: Vec<Row>,
    width: usize,
    next: &'a mut u32,
}

impl Markdown<'_> {
    fn add(&mut self, rows: Vec<Row>) {
        for row in rows {
            if matches!(row.kind, RowKind::Table { .. }) {
                self.cells.push(row);
            } else {
                self.flush();
                self.lines
                    .extend(markdown_row(row, self.width, 0, 0, self.next));
            }
        }
    }

    fn flush(&mut self) {
        if self.cells.is_empty() {
            return;
        }

        let held = table_columns(&self.cells);
        let width = self.width;
        if let Some(lines) = table::painted(&self.cells, width, self.next) {
            self.cells.clear();
            self.lines.extend(lines);
            return;
        }

        // No table fits: the same cells, one row each, in table order.
        for (at, row) in std::mem::take(&mut self.cells).into_iter().enumerate() {
            let at = u32::try_from(at).unwrap_or(u32::MAX);
            let lines = markdown_row(row, width, at, held, self.next);
            self.lines.extend(lines);
        }
    }

    /// A blank source line inside a block: it draws nothing, and copies as
    /// the paragraph break it is.
    fn blank(&mut self) -> Line {
        invisible(
            Line::default(),
            Some(RowSource::blank()),
            Place::Blank,
            self.next,
        )
    }
}

/// The columns a table has: its longest row's cells, so the table and the
/// narrow fallback emit the same one at any width.
fn table_columns(rows: &[Row]) -> u32 {
    let most = rows
        .iter()
        .map(|row| match &row.kind {
            RowKind::Table { cells, .. } => cells.len(),
            _ => 0,
        })
        .max()
        .unwrap_or(0);

    u32::try_from(most).unwrap_or(u32::MAX)
}

/// Draw one parsed row, naming it (and every cell it holds) in reading order.
/// `at` is its place in its table, and `held` how many columns that table has.
fn markdown_row(row: Row, width: usize, at: u32, held: u32, next: &mut u32) -> Vec<Line> {
    let Row {
        kind, line, source, ..
    } = row;

    let line = match kind {
        RowKind::List { indent, marker, .. } => {
            let prefix = format!("{}{marker} ", " ".repeat(usize::from(indent)));
            let hang = usize::from(indent) + columns(&marker) + 1;
            let (row, content) = named(line, source, next);
            // The marker is drawn, not written here: it stays chrome, and the
            // row's own text keeps the columns a copy reads. A marker with no
            // words after it draws nothing, and is named all the same.
            let mut drawn = Line::new(Style::Marker, &prefix);
            drawn.spans.extend(content.spans);

            return keep_indent(named_only(drawn, &row), width, hang);
        }
        RowKind::Quote => {
            let (row, content) = named(line, source, next);
            let mut drawn = Line::new(Style::Muted, "  ");
            drawn.spans.extend(content.spans);

            named_only(drawn, &row)
        }
        RowKind::Rule => {
            let mut drawn = wrap(&Line::new(Style::Chrome, &"─".repeat(width)), width);
            let first = match drawn.first_mut() {
                Some(first) => std::mem::take(first),
                None => Line::default(),
            };
            let named = invisible(first, source, Place::Rule, next);
            match drawn.first_mut() {
                Some(first) => *first = named,
                None => drawn.push(named),
            }

            return drawn;
        }
        RowKind::Table { cells, header } => {
            let mut drawn = Line::default();
            for (col, cell) in cells.into_iter().enumerate() {
                if col > 0 {
                    drawn = drawn.and(Style::Chrome, " │ ".into());
                }
                let place = Place::Cell {
                    row: at,
                    col: u32::try_from(col).unwrap_or(u32::MAX),
                    columns: held,
                    header,
                };
                drawn.spans.extend(cell_line(cell, place, next).spans);
            }
            drawn
        }
        _ => named(line, source, next).1,
    };

    keep(line, width)
}

/// One table cell, named and placed so a copy emits it in table order
/// whatever the layout did to the rows it wraps into.
pub(super) fn cell_line(cell: Cell, place: Place, next: &mut u32) -> Line {
    let at = take(next);
    let row = Arc::new(match cell.source {
        Some(source) => source.placed(place).at(at),
        None => RowSource::own(cell.line.text()).placed(place).at(at),
    });

    name(cell.line, &row)
}

/// The line's spans named by one logical row, the row built from `source`
/// when the parser recorded one and from the line's own text otherwise.
fn named(line: Line, source: Option<RowSource>, next: &mut u32) -> (Arc<RowSource>, Line) {
    let at = take(next);
    let row = Arc::new(match source {
        Some(source) => source.at(at),
        None => RowSource::own(line.text()).at(at),
    });

    (row.clone(), name(line, &row))
}

/// The line's spans named by `row`, each at the byte of its text it starts.
///
/// The spans are the row's own drawing, so their bytes run in order; nothing
/// is parsed again, and chrome added after this stays uncopyable.
fn name(line: Line, row: &Arc<RowSource>) -> Line {
    let mut at = 0;
    let spans = line
        .spans
        .into_iter()
        .map(|span| {
            let named = Span::at(span.style, span.text, row, at);
            at += named.text.len() as u32;
            named
        })
        .collect();

    Line { spans, ..line }
}

/// The row named by one span of it, the spans around that one drawn only.
///
/// A call's head says what it ran as in the same row as what it asks for: the
/// shell's name is chrome, and a copy of the row reads the request alone.
pub(super) fn named_span(line: Line, index: usize, next: &mut u32) -> Line {
    let at = take(next);
    let mut line = line;
    let Some(span) = line.spans.get_mut(index) else {
        return line;
    };
    let row = Arc::new(RowSource::own(span.text.as_str()).at(at));

    line.spans[index] = Span::at(span.style, span.text.as_str(), &row, 0);

    line
}

/// A row that draws no text of its own (a rule, a blank line), named so a
/// copy still reaches it. Its zero columns are not text: they are the row's
/// name, and the source it copies by.
fn invisible(line: Line, source: Option<RowSource>, place: Place, next: &mut u32) -> Line {
    let at = take(next);
    let row = Arc::new(source.unwrap_or_default().placed(place).at(at));

    named_only(line, &row)
}

/// The line named by the row it stands for, when nothing else of it can be
/// reached: a bare `>`, a marker with no words after it.
fn named_only(mut line: Line, row: &Arc<RowSource>) -> Line {
    if line.spans.iter().any(|span| span.slot.is_some()) {
        return line;
    }
    line.spans.push(Span::at(Style::Chrome, "", row, 0));

    line
}

/// Format execution time compactly, or a turn's total with spaced units: a
/// tenth of a second under one, and past a minute the two largest units
/// there are, so that eleven hours reads `11h 00m`.
pub(super) fn duration(ms: u64, spaced: bool) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        return if spaced || ms.is_multiple_of(1000) {
            format!("{seconds}s")
        } else {
            format!("{}.{:01}s", seconds, (ms % 1000) / 100)
        };
    }

    lh_core::time::span(seconds, spaced)
}

/// Show known compaction measurements without an orphaned arrow.
pub(super) fn edit(edited: &Edited) -> String {
    let label = match edited.kind() {
        EditKind::Compaction => "compacted",
        EditKind::Manual => "edited",
    };
    let measurement = match (edited.before, edited.after) {
        (Some(before), Some(after)) => format!("{} → {}", tokens(before), tokens(after)),
        (Some(count), None) | (None, Some(count)) => tokens(count),
        (None, None) => return label.into(),
    };

    format!("{label} · {measurement}")
}

/// A withholding in one row: the files no request carries again, or, where
/// the retry without them was refused as well, the files that go again.
pub(super) fn withheld(refused: &Refused) -> String {
    let labels: Vec<String> = refused.files.iter().map(Media::label).collect();
    let word = match refused.standing {
        Standing::Refused | Standing::Unanswered => "sent again",
        _ => "withheld",
    };

    format!("{word} · {}", labels.join(", "))
}

/// Why: the request that carried them was refused, and what the retry that
/// left them out proved about them.
pub(super) fn refused(refused: &Refused) -> String {
    let carried = match refused.files.len() {
        1 => "it",
        _ => "them",
    };
    let retry = match refused.standing {
        Standing::Out => "",
        Standing::Accepted => ", and the retry without it was accepted",
        Standing::Past => ", and the retry without it was not refused",
        Standing::Refused => ", and the retry without it was refused too",
        Standing::Unanswered => ", and the retry without it was never answered",
    };

    format!(
        "the request that carried {carried} was refused (400){retry}: {}",
        refused.detail
    )
}

const UNKNOWN: &str = "UnknownError";

/// The longest reason a footer says beside an error's name, in bytes.
const REASON_LIMIT: usize = 120;

/// What failed: the error's name, with its reason where that is short. The
/// rest of the detail, and a longer reason, are the ledger's.
fn cause(failure: &Failure) -> &str {
    let error = failure.error.as_deref().unwrap_or(UNKNOWN);
    let detail = failure.detail.as_deref().unwrap_or_default();
    let head = detail.split(" · ").next().unwrap_or_default();
    let reason = head
        .strip_prefix(error)
        .and_then(|rest| rest.strip_prefix(": "));

    match reason {
        Some(reason) if reason.len() <= REASON_LIMIT && !reason.contains('\n') => head,
        _ => error,
    }
}

/// The turn's end in one line: its outcome, its recorded total, the local
/// time it ended and the usage known of it. None until the turn has ended.
pub(super) fn footer_line(turn: &Turn, billing: Billing, env: &Env) -> Option<(String, Style)> {
    let End::Done(done) = &turn.end else {
        return None;
    };
    let mut parts = Vec::new();
    match done.outcome {
        Outcome::Completed => {}
        Outcome::Cancelled => parts.push("cancelled".into()),
        Outcome::ApprovalRequired => parts.push("approval required".into()),
        Outcome::Failed => {
            let failure = done.failure.as_ref();
            parts.push(format!("failed: {}", failure.map_or(UNKNOWN, cause)));

            if let Some(at) = done.resets_ms {
                let ended = Some(done.timing.ended_unix_ms);
                let at = calendar::near(at, ended, env.utc_offset_seconds);

                parts.push(format!("limit resets {at}"));
            }
        }
    }

    parts.push(duration(done.timing.total_ms, true));
    parts.push(calendar::time(
        done.timing.ended_unix_ms,
        env.utc_offset_seconds,
    ));

    let usage = &turn.usage;
    let money = (billing != Billing::Plan).then(|| usage.money()).flatten();
    if let Some(money) = money {
        parts.push(money);
    } else if usage.prompt > 0 || usage.completion > 0 {
        parts.push(format!(
            "{} tok",
            tokens(usage.prompt.saturating_add(usage.completion))
        ));
    }

    // The first output stands in for the decode rate, where no rate says how
    // fast the reply streamed.
    if per_second(usage.decode).is_none()
        && let Some(first) = turn.first_output_ms
    {
        let elapsed = if first < 1000 {
            format!("{first}ms")
        } else {
            duration(first, false)
        };
        parts.push(format!("request TTFT {elapsed}"));
    }

    // A turn that failed says so where the eye lands when it looks for how
    // the turn went.
    let style = match done.outcome {
        Outcome::Failed => Style::Fault,
        _ => Style::Muted,
    };

    Some((parts.join(" · "), style))
}

/// Render the outcome, recorded total, local end time and known usage price.
pub(super) fn footer(
    turn: &Turn,
    billing: Billing,
    env: &Env,
    width: usize,
    next: &mut u32,
) -> Vec<Line> {
    match footer_line(turn, billing, env) {
        Some((line, style)) => text(&line, style, width, next),
        None => Vec::new(),
    }
}

/// Tokens a second over the time they took, where both are known.
fn per_second(rate: Rate) -> Option<f64> {
    (rate.tokens != 0 && rate.ms != 0).then(|| rate.tokens as f64 * 1000.0 / rate.ms as f64)
}

/// Show each recorded phase in phase order, usage counts, then failure detail.
pub(super) fn ledger(
    turn: &Turn,
    done: &Done,
    env: &Env,
    width: usize,
    next: &mut u32,
) -> Vec<Line> {
    let mut lines = Vec::new();
    for fact in ledger_facts(turn, done, env) {
        lines.extend(text(&fact, Style::Muted, width, next));
    }

    if let Some(detail) = done
        .failure
        .as_ref()
        .and_then(|failure| failure.detail.as_deref())
    {
        lines.extend(text(detail, Style::Fault, width, next));
    }
    lines
}

/// The same ledger with no width, for a surface that places its own: one
/// recorded fact each line, then how the turn failed.
pub(super) fn ledger_detail(turn: &Turn, done: &Done, env: &Env) -> String {
    let mut facts = ledger_facts(turn, done, env);
    if let Some(detail) = done
        .failure
        .as_ref()
        .and_then(|failure| failure.detail.as_deref())
        .filter(|detail| !detail.is_empty())
    {
        facts.push(detail.to_owned());
    }
    facts.join("\n")
}

/// What a turn's ledger records: when it ended, its phases, what it counted.
fn ledger_facts(turn: &Turn, done: &Done, env: &Env) -> Vec<String> {
    let ended = calendar::datetime(done.timing.ended_unix_ms, env.utc_offset_seconds);
    let mut facts = vec![format!("ended · {ended}")];
    for (phase, ms) in &done.timing.by_phase {
        facts.push(format!("{} · {}", phase.label(), duration(*ms, true)));
    }

    let usage = &turn.usage;
    facts.push(format!(
        "{} in · {} out · {} cached",
        tokens(usage.prompt),
        tokens(usage.completion),
        tokens(usage.cached),
    ));

    let speeds: Vec<String> = [("enc", usage.encode), ("dec", usage.decode)]
        .into_iter()
        .filter_map(|(label, rate)| {
            per_second(rate).map(|speed| format!("{label} {speed:.1} tok/s"))
        })
        .collect();
    if !speeds.is_empty() {
        facts.push(speeds.join(" · "));
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn's time on the border, and how long a call or a phase took, in
    /// the two largest units there are past a minute: eleven hours is hours,
    /// never the six hundred and sixty minutes it also is.
    #[test]
    fn a_long_time_reads_in_its_two_largest_units() {
        for (ms, spaced, compact) in [
            (0, "0s", "0s"),
            (500, "0s", "0.5s"),
            (1_000, "1s", "1s"),
            (1_500, "1s", "1.5s"),
            (59_000, "59s", "59s"),
            (59_999, "59s", "59.9s"),
            (60_000, "1m 00s", "1m00s"),
            (3_599_000, "59m 59s", "59m59s"),
            (3_600_000, "1h 00m", "1h00m"),
            // Eleven hours, 0 minutes, 32 seconds.
            (39_632_000, "11h 00m", "11h00m"),
            (86_399_000, "23h 59m", "23h59m"),
            (86_400_000, "1d 00h", "1d00h"),
            (3 * 86_400_000 + 5 * 3_600_000 + 61_000, "3d 05h", "3d05h"),
        ] {
            assert_eq!(duration(ms, true), spaced, "{ms} ms, spaced");
            assert_eq!(duration(ms, false), compact, "{ms} ms, compact");
        }
    }
}
