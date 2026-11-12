//! Width-bounded leaf rendering and recorded turn facts.
use super::Env;
use lh_core::usage::dollars;
use lh_front::{
    Line,
    line::{Row, RowKind, Style, tokens},
    markdown::Blocks,
};
use lh_session::{
    history::{Edited, End, Turn},
    record::{Done, EditKind, Outcome},
};

/// Wrap escaped spans and enforce the bound even for an overwide grapheme.
fn wrap(line: Line, width: usize) -> Vec<Line> {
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
        .flat_map(|raw| wrap(Line::new(style, raw), width))
        .collect()
}

/// Render markdown through the front's parser, without a second view model.
pub(super) fn markdown(text: &str, width: usize) -> Vec<Line> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut parser = Blocks::default();
    let mut lines = Vec::new();

    for raw in text.split('\n') {
        let blank = raw.trim().is_empty() && !parser.fenced();
        match parser.push(raw, Style::Plain) {
            Ok(rows) => lines.extend(rows.into_iter().flat_map(|row| markdown_row(row, width))),
            Err(_) => {
                lines.extend(
                    parser
                        .flush()
                        .into_iter()
                        .flat_map(|row| markdown_row(row, width)),
                );
                lines.extend(self::text(raw, Style::Plain, width));
            }
        }
        if blank {
            lines.push(Line(Vec::new()));
        }
    }

    lines.extend(
        parser
            .flush()
            .into_iter()
            .flat_map(|row| markdown_row(row, width)),
    );
    lines
}

/// Materialize the structural markers not stored in a markdown row's spans.
fn markdown_row(row: Row, width: usize) -> Vec<Line> {
    let line = match row.kind {
        RowKind::List { depth, marker, .. } => {
            let prefix = format!("{}{marker} ", "  ".repeat(usize::from(depth)));
            let mut line = Line::new(Style::Accent, &prefix);
            line.0.extend(row.line.0);
            line
        }
        RowKind::Quote => {
            let mut line = Line::new(Style::Secondary, "  ");
            line.0.extend(row.line.0);
            line
        }
        RowKind::Rule => Line::new(Style::Secondary, &"─".repeat(width)),
        RowKind::Table { cells, .. } => {
            let mut line = Line(Vec::new());
            for (index, cell) in cells.into_iter().enumerate() {
                if index > 0 {
                    line = line.and(Style::Secondary, " │ ".into());
                }
                line.0.extend(cell.line.0);
            }
            line
        }
        _ => row.line,
    };

    wrap(line, width)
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

/// Derive local hours and minutes solely from the recorded wall time and offset.
fn wall(ms: u64, env: &Env) -> String {
    let seconds = i128::from(ms / 1000) + i128::from(env.utc_offset_seconds);
    let day = seconds.rem_euclid(86_400);

    format!("{:02}:{:02}", day / 3600, day % 3600 / 60)
}

/// Render the outcome, recorded total, local end time and known usage price.
pub(super) fn footer(turn: &Turn, env: &Env, width: usize) -> Vec<Line> {
    let End::Done(done) = &turn.end else {
        return Vec::new();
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
    parts.push(wall(done.timing.ended_unix_ms, env));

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

    text(&parts.join(" · "), Style::Secondary, width)
}

/// Show each recorded phase in phase order, usage counts, then failure detail.
pub(super) fn ledger(turn: &Turn, done: &Done, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    for (phase, ms) in &done.timing.by_phase {
        let fact = format!("{} · {}", phase.label(), duration(*ms, true));
        lines.extend(text(&fact, Style::Secondary, width));
    }

    let usage = &turn.usage;
    let counts = format!(
        "{} in · {} out · {} cached",
        tokens(usage.prompt),
        tokens(usage.completion),
        tokens(usage.cached),
    );
    lines.extend(text(&counts, Style::Secondary, width));

    if let Some(detail) = done
        .failure
        .as_ref()
        .and_then(|failure| failure.detail.as_deref())
    {
        lines.extend(text(detail, Style::Secondary, width));
    }
    lines
}
