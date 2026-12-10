//! The top banner of a conversation: the program's mark beside three lines —
//! name and version, shells, and MCP servers. It sits at the top of the
//! scrollable history and stays there as the conversation grows.
use super::App;
use lh_core::argv::Shell;
use lh_front::{
    Line,
    line::{Span, Style},
    width::columns,
};
use lh_session::protocol::Glance;

/// The program's mark, two levers, in three rows of half blocks:
///
/// ```text
/// ....##....##
/// ..####..####
/// ############
/// ```
const MARK: [&str; 3] = ["    ▄█    ▄█", "  ▄███  ▄███", "▄█████▄█████"];
/// The compact two-character mark shown before the title when the screen is too
/// narrow for the full 3-row mark: two lower-right triangular glyphs (U+1FB4A).
const SMALL_MARK: &str = "🭊🭊";
/// The cells the mark takes, with the space between it and the lines.
const MARK_WIDTH: usize = 14;
/// The fewest cells the lines beside the mark are left.
const BESIDE: usize = 24;
/// The blank cells around the mark and its lines: one row above, two at
/// each side.
const PAD_TOP: usize = 1;
const PAD_X: usize = 2;

impl App {
    /// The top banner for a conversation laid out at `width`: empty until the
    /// start of the session is loaded, or when the program has no name to
    /// stand its mark by.
    pub(super) fn banner(&self, width: usize) -> Vec<Line> {
        let mirror = &self.view.mirror;
        if width == 0
            || mirror.head().is_none()
            || mirror.history().first() != 0
            || self.origin.program.is_empty()
        {
            return Vec::new();
        }

        let inner = width.saturating_sub(PAD_X * 2);
        let marked = inner >= MARK_WIDTH + BESIDE;
        let room = if marked { inner - MARK_WIDTH } else { width };

        // The mark stands beside the program (with muted version) and what
        // the session has: its shells' variables and its MCP servers, each
        // said where it has one. A line that would only read `none` is left
        // out: it says nothing that can change.
        let mut lines = vec![title_line(&self.origin.program, !marked)];
        if let Some(shells) = shells(&mirror.glance.shells, room) {
            lines.push(Line::new(Style::Muted, &shells));
        }
        if let Some(mcp) = mcp(&mirror.glance, room) {
            lines.push(Line::new(Style::Muted, &mcp));
        }

        if !marked {
            return lines.into_iter().map(|line| clip(line, width)).collect();
        }

        // The mark is three rows tall: a line left out because it would only
        // read `none` leaves its row's text empty, not the mark short.
        while lines.len() < MARK.len() {
            lines.push(Line::default());
        }

        let pad = " ".repeat(PAD_X);
        let mut out = Vec::with_capacity(PAD_TOP + MARK.len());

        for _ in 0..PAD_TOP {
            out.push(Line::default());
        }
        for (at, line) in lines.into_iter().enumerate() {
            let mut line = clip(line, room);

            if let Some(mark) = MARK.get(at) {
                line.spans.insert(
                    0,
                    Span::of(Style::Text, format!("{pad}{mark:<MARK_WIDTH$}")),
                );
            }
            out.push(line);
        }

        out
    }
}

/// Formats `program` (e.g. `"lever harness v0.1.0"`) with the name in heading
/// style and the trailing version in muted gray. On narrow screens (`small`),
/// prefixes the compact two-triangle mark `🭊🭊 `.
fn title_line(program: &str, small: bool) -> Line {
    let mut line = if small {
        Line::new(Style::Text, &format!("{SMALL_MARK} "))
    } else {
        Line::default()
    };

    if let Some((name, version)) = program.rsplit_once(" v") {
        line = line
            .and(Style::Heading, name.to_owned())
            .and(Style::Muted, format!(" v{version}"));
    } else {
        line = line.and(Style::Heading, program.to_owned());
    }

    line
}

/// Every shell of the session on one line showing only its variables (`cwd`,
/// `env`, `stdin`), omitting the verbose launcher command; fits into `width`
/// with `[N more]` when items overflow. Nothing where the session runs none.
fn shells(shells: &[Shell], width: usize) -> Option<String> {
    if shells.is_empty() {
        return None;
    }

    if let [only] = shells {
        let vars = crate::shell_vars(only);
        if vars.is_empty() {
            return Some(only.name.clone());
        }
        return Some(fit_list(&format!("{}: ", only.name), &vars, ", ", width));
    }

    let parts: Vec<String> = shells
        .iter()
        .map(|shell| {
            let vars = crate::shell_vars(shell);
            if vars.is_empty() {
                shell.name.clone()
            } else {
                format!("{}: {}", shell.name, vars.join(", "))
            }
        })
        .collect();

    Some(fit_list("", &parts, " · ", width))
}

/// The MCP servers the conversation holds, and those turned off; fits into
/// `width` with `[N more]` when servers overflow. Nothing where it holds
/// none.
fn mcp(glance: &Glance, width: usize) -> Option<String> {
    let held = glance
        .held
        .get("mcp")
        .map(Vec::as_slice)
        .unwrap_or_default();

    if held.is_empty() {
        return None;
    }

    let is_off = |name: &&String| glance.off.get("mcp").is_some_and(|off| off.contains(*name));
    let (off, on): (Vec<_>, Vec<_>) = held.iter().partition(is_off);

    if off.is_empty() {
        let items: Vec<String> = on.into_iter().cloned().collect();
        return Some(fit_list("mcp: ", &items, ", ", width));
    }

    let join = |names: &[&String]| match names {
        [] => "none".to_owned(),
        names => names
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    let full = format!("mcp: {} · off: {}", join(&on), join(&off));
    if columns(&full) <= width {
        return Some(full);
    }

    let mut items: Vec<String> = on.into_iter().cloned().collect();
    items.extend(off.into_iter().map(|name| format!("{name} (off)")));
    Some(fit_list("mcp: ", &items, ", ", width))
}

/// Joins `items` after `prefix` separated by `sep` within `width` columns,
/// appending ` [N more]` when trailing items do not fit.
fn fit_list(prefix: &str, items: &[String], sep: &str, width: usize) -> String {
    if items.is_empty() {
        return format!("{prefix}none");
    }

    let full = format!("{prefix}{}", items.join(sep));
    if columns(&full) <= width || items.len() == 1 {
        return full;
    }

    // Try the largest non-empty prefix of items that fits with ` [N more]`.
    for keep in (1..items.len()).rev() {
        let candidate = format!(
            "{prefix}{} [{} more]",
            items[..keep].join(sep),
            items.len() - keep
        );
        if columns(&candidate) <= width {
            return candidate;
        }
    }

    // Even the first item alone exceeds `width` with ` [N more]`: clip the
    // first item with `…` so the overflow count stays visible when room allows.
    let suffix = format!(" [{} more]", items.len() - 1);
    let prefix_w = columns(prefix);
    let suffix_w = columns(&suffix);
    if prefix_w + suffix_w + 2 <= width {
        let avail = width - prefix_w - suffix_w - 1;
        let head = Line::new(Style::Muted, &items[0]).clip(avail).text();
        return format!("{prefix}{head}…{suffix}");
    }

    full
}

/// Fits `line` into `width` columns on one row, ending in `…` if cut.
fn clip(line: Line, width: usize) -> Line {
    if columns(&line.text()) <= width {
        return line;
    }

    line.clip(width.saturating_sub(1))
        .and(Style::Muted, "…".into())
}
