//! Width-bounded leaf rendering and recorded turn facts.
use super::{Env, calendar, table};
use lh_core::usage::{Rate, dollars};
use lh_front::{
    Line,
    line::{Row, RowKind, Style, tokens},
    markdown::Blocks,
    width::columns,
};
use lh_session::{
    history::{Edited, End, Turn},
    record::{Done, EditKind, Outcome},
};

/// Wrap escaped spans and enforce the bound even for an overwide grapheme.
pub(super) fn wrap(line: &Line, width: usize) -> Vec<Line> {
    line.wrap(width)
        .into_iter()
        .map(|line| line.clip(width))
        .collect()
}

/// Preserve source line breaks, escaping control bytes before wrapping.
pub(super) fn text(text: &str, style: Style, width: usize) -> Vec<Line> {
    if text.is_empty() {
        return Vec::new();
    }

    text.split('\n')
        .flat_map(|raw| wrap(&Line::new(style, raw), width))
        .collect()
}

/// What a person wrote, standing on the ground a message of theirs has.
pub(super) fn words(written: &str, width: usize) -> Vec<Line> {
    text(written, Style::Prompt, width)
        .into_iter()
        .map(|line| line.on(Some(Style::Paper)))
        .collect()
}

/// Render markdown through the front's parser, without a second view model.
pub(super) fn markdown(text: &str, width: usize) -> Vec<Line> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut parser = Blocks::default();
    let mut layout = Markdown {
        lines: Vec::new(),
        cells: Vec::new(),
        width,
    };

    for raw in text.split('\n') {
        let blank = raw.trim().is_empty() && !parser.fenced();
        match parser.push(raw, Style::Text) {
            Ok(rows) => layout.add(rows),
            Err(_) => {
                layout.add(parser.flush());
                layout.flush();
                layout.lines.extend(self::text(raw, Style::Text, width));
            }
        }
        if blank {
            layout.flush();
            layout.lines.push(Line::default());
        }
    }

    layout.add(parser.flush());
    layout.flush();
    layout.lines
}

struct Markdown {
    lines: Vec<Line>,
    cells: Vec<Row>,
    width: usize,
}

impl Markdown {
    fn add(&mut self, rows: Vec<Row>) {
        for row in rows {
            if matches!(row.kind, RowKind::Table { .. }) {
                self.cells.push(row);
            } else {
                self.flush();
                self.lines.extend(markdown_row(row, self.width));
            }
        }
    }

    fn flush(&mut self) {
        if let Some(table) = table::boxed(&self.cells, self.width) {
            self.lines.extend(table);
            self.cells.clear();
        } else {
            let width = self.width;
            self.lines.extend(
                self.cells
                    .drain(..)
                    .flat_map(|row| markdown_row(row, width)),
            );
        }
    }
}

/// Materialize the structural markers not stored in a markdown row's spans.
fn markdown_row(row: Row, width: usize) -> Vec<Line> {
    if let RowKind::List { depth, marker, .. } = row.kind {
        let prefix = format!("{}{marker} ", "  ".repeat(usize::from(depth)));
        let indent = usize::from(depth) * 2 + columns(&marker) + 1;
        let mut line = Line::new(Style::Marker, &prefix);
        line.spans.extend(row.line.spans);

        return line
            .wrap_indent(width, indent)
            .into_iter()
            .map(|line| line.clip(width))
            .collect();
    }

    let line = match row.kind {
        RowKind::Quote => {
            let mut line = Line::new(Style::Muted, "  ");
            line.spans.extend(row.line.spans);
            line
        }
        RowKind::Rule => Line::new(Style::Chrome, &"─".repeat(width)),
        RowKind::Table { cells, .. } => {
            let mut line = Line::default();
            for (index, cell) in cells.into_iter().enumerate() {
                if index > 0 {
                    line = line.and(Style::Chrome, " │ ".into());
                }
                line.spans.extend(cell.line.spans);
            }
            line
        }
        _ => row.line,
    };

    wrap(&line, width)
}

/// Format execution time compactly, or a turn's total with spaced units.
pub(super) fn duration(ms: u64, spaced: bool) -> String {
    let seconds = ms / 1000;
    if seconds < 60 {
        return if spaced || ms.is_multiple_of(1000) {
            format!("{seconds}s")
        } else {
            format!("{}.{:01}s", seconds, (ms % 1000) / 100)
        };
    }

    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if spaced {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{minutes}m{seconds:02}s")
    }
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

/// The turn's end in one line: its outcome, its recorded total, the local
/// time it ended and the usage known of it. None until the turn has ended.
pub(super) fn footer_line(turn: &Turn, env: &Env) -> Option<(String, Style)> {
    let End::Done(done) = &turn.end else {
        return None;
    };
    let mut parts = Vec::new();
    match done.outcome {
        Outcome::Completed => {}
        Outcome::Cancelled => parts.push("cancelled".into()),
        Outcome::ApprovalRequired => parts.push("approval required".into()),
        Outcome::Failed => {
            let error = done
                .failure
                .as_ref()
                .and_then(|failure| failure.error.as_deref());
            parts.push(format!("failed: {}", error.unwrap_or("UnknownError")));
        }
    }

    parts.push(duration(done.timing.total_ms, true));
    parts.push(calendar::time(
        done.timing.ended_unix_ms,
        env.utc_offset_seconds,
    ));

    let usage = &turn.usage;
    if usage.priced && usage.unpriced {
        // The spine does not yet carry an unpriced-token subtotal.
        parts.push(format!("{} + unpriced tokens", dollars(usage.cost_usd)));
    } else if let Some(cost) = usage.cost() {
        parts.push(cost);
    } else if usage.prompt > 0 || usage.completion > 0 {
        parts.push(format!(
            "{} tok",
            tokens(usage.prompt.saturating_add(usage.completion))
        ));
    }

    parts.extend(speed("encode", usage.encode));
    if let Some(decode) = speed("decode", usage.decode) {
        parts.push(decode);
    } else if let Some(first) = turn.first_output_ms {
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
pub(super) fn footer(turn: &Turn, env: &Env, width: usize) -> Vec<Line> {
    match footer_line(turn, env) {
        Some((line, style)) => text(&line, style, width),
        None => Vec::new(),
    }
}

fn speed(label: &str, rate: Rate) -> Option<String> {
    if rate.tokens == 0 || rate.ms == 0 {
        return None;
    }

    let per_second = rate.tokens as f64 * 1000.0 / rate.ms as f64;
    Some(format!("{label} {per_second:.1} tok/s"))
}

/// Show each recorded phase in phase order, usage counts, then failure detail.
pub(super) fn ledger(turn: &Turn, done: &Done, env: &Env, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    for fact in ledger_facts(turn, done, env) {
        lines.extend(text(&fact, Style::Muted, width));
    }

    if let Some(detail) = done
        .failure
        .as_ref()
        .and_then(|failure| failure.detail.as_deref())
    {
        lines.extend(text(detail, Style::Fault, width));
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
    facts
}
