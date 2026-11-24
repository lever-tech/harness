//! A session nothing happened in yet says how to begin: what sends, where
//! every command and every key is, and what its commands run through. It is
//! an aside at the top of the screen: the first thing that happens takes its
//! place, and on a small screen whatever must be read does. Where there is
//! room for it whole, the program's mark stands beside it, with its name:
//! the one place it shows.
use super::App;
use crate::{
    command::{Action, Focus},
    page::lines::live::{Fact, Weight},
};
use lh_front::{Line, line::Style};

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
const BESIDE: usize = 40;
/// The blank cells around the mark and its lines: one row above, two at
/// each side.
const PAD_TOP: usize = 1;
const PAD_X: usize = 2;

impl App {
    pub(super) fn start(&self, width: usize) -> Option<Fact> {
        let mirror = &self.view.mirror;
        let whole = mirror.head().is_some() && mirror.history().first() == 0;
        let known = whole && !mirror.glance.model.is_empty();
        let begun = !mirror.history().nodes().is_empty() || !mirror.glance.queue.is_empty();

        if !known || begun {
            return None;
        }

        let draft = Focus::Composer;
        let key = |action, does: &str| {
            let chord = self.chord(action, draft)?;

            Some(format!("{chord} {does}"))
        };

        // Every key is listed from the history, one key further.
        let help = self.chord(Action::Help, Focus::History);
        let help =
            help.and_then(|help| key(Action::Focus(Focus::History), &format!("{help} every key")));

        let keys = [
            key(Action::Send, "sends"),
            key(Action::Palette, "every command"),
            help,
        ];
        let keys: Vec<String> = keys.into_iter().flatten().collect();

        let mut said = vec![keys.join(" · ")];

        for shell in &mirror.glance.shells {
            said.push(format!(
                "{} runs commands as `{}`",
                shell.name,
                shell.display()
            ));
        }

        // What the conversation will be told its MCP servers are, and what
        // the person turned off of them.
        let glance = &mirror.glance;
        let held = glance
            .held
            .get("mcp")
            .map(Vec::as_slice)
            .unwrap_or_default();

        if !held.is_empty() {
            let is_off =
                |name: &&String| glance.off.get("mcp").is_some_and(|off| off.contains(*name));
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

            said.push(has);
        }

        let wrapped = |width: usize| -> Vec<Line> {
            let lines = said.iter().map(|text| Line::new(Style::Muted, text));

            lines.flat_map(|line| line.wrap(width)).collect()
        };
        let inner = width.saturating_sub(PAD_X * 2);
        let lines = match self.marked(wrapped(inner.saturating_sub(MARK_WIDTH)), inner) {
            Some(lines) => lines,
            None => wrapped(width),
        };

        Some(Fact::new(Weight::Aside, lines))
    }

    /// The mark beside the program's name and `lines`, which are as wide
    /// as it leaves them: only where all of it shows, and the lines keep
    /// their room.
    fn marked(&self, lines: Vec<Line>, width: usize) -> Option<Vec<Line>> {
        let program = &self.origin.program;
        let rows = (lines.len() + 1).max(MARK.len());

        // An aside has a third of the screen's rows.
        let fits = width >= MARK_WIDTH + BESIDE && rows + PAD_TOP <= usize::from(self.height) / 3;

        if program.is_empty() || !fits {
            return None;
        }

        let name = Line::new(Style::Heading, program);
        let mut lines: Vec<Line> = std::iter::once(name).chain(lines).collect();
        lines.resize_with(rows, Line::default);

        let pad = " ".repeat(PAD_X);
        for (row, line) in lines.iter_mut().enumerate() {
            let mark = MARK.get(row).copied().unwrap_or_default();
            let mark = format!("{pad}{mark:<MARK_WIDTH$}");

            line.spans.insert(0, (Style::Text, mark));
        }

        for _ in 0..PAD_TOP {
            lines.insert(0, Line::default());
        }

        Some(lines)
    }
}
