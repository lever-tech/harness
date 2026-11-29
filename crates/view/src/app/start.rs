//! The top banner of a conversation: the program's mark beside up to three
//! lines — name and version, shells, and MCP servers. It sits at the top of
//! the scrollable history and stays there as the conversation grows.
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
    /// start of the session is loaded, or when nothing is named to show.
    pub(super) fn banner(&self, width: usize) -> Vec<Line> {
        let mirror = &self.view.mirror;
        if width == 0 || mirror.head().is_none() || mirror.history().first() != 0 {
            return Vec::new();
        }

        let mut lines = Vec::with_capacity(MARK.len());

        if !self.origin.program.is_empty() {
            lines.push(Line::new(Style::Heading, &self.origin.program));
        }
        if let Some(shells) = shells(&mirror.glance.shells) {
            lines.push(Line::new(Style::Muted, &shells));
        }
        if let Some(mcp) = mcp(&mirror.glance) {
            lines.push(Line::new(Style::Muted, &mcp));
        }
        if lines.is_empty() {
            return Vec::new();
        }

        let inner = width.saturating_sub(PAD_X * 2);
        let marked = !self.origin.program.is_empty() && inner >= MARK_WIDTH + BESIDE;

        if !marked {
            return lines.into_iter().map(|line| clip(line, width)).collect();
        }

        let room = inner - MARK_WIDTH;
        let pad = " ".repeat(PAD_X);
        let mut out = Vec::with_capacity(PAD_TOP + MARK.len());

        for _ in 0..PAD_TOP {
            out.push(Line::default());
        }
        for (row, mark) in MARK.iter().enumerate() {
            let mut line = lines
                .get(row)
                .cloned()
                .map_or_else(Line::default, |line| clip(line, room));
            let prefix = if line.spans.is_empty() {
                format!("{pad}{mark}")
            } else {
                format!("{pad}{mark:<MARK_WIDTH$}")
            };

            line.spans.insert(0, Span::of(Style::Text, prefix));
            out.push(line);
        }

        out
    }
}

/// Every shell of the session on one line, with its launcher and parameters.
fn shells(shells: &[Shell]) -> Option<String> {
    if shells.is_empty() {
        return None;
    }

    let parts: Vec<String> = shells
        .iter()
        .map(|shell| format!("{}: {}", shell.name, shell.display()))
        .collect();

    Some(parts.join(" · "))
}

/// The MCP servers the conversation holds, and those turned off.
fn mcp(glance: &Glance) -> Option<String> {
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
    let names = |names: Vec<&String>| match names.as_slice() {
        [] => "none".to_owned(),
        names => names
            .iter()
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    };
    let mut has = format!("mcp servers: {}", names(on));

    if !off.is_empty() {
        has += &format!(" · off: {}", names(off));
    }

    Some(has)
}

/// Fits `line` into `width` columns on one row, ending in `…` if cut.
fn clip(line: Line, width: usize) -> Line {
    if columns(&line.text()) <= width {
        return line;
    }

    line.clip(width.saturating_sub(1))
        .and(Style::Muted, "…".into())
}
