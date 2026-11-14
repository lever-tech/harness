//! A session nothing happened in yet says how to begin: what sends, where
//! every command and every key is, and what its commands run through. It is
//! an aside: the first thing that happens takes its place, and on a small
//! screen whatever must be read does.
use super::App;
use crate::{
    command::{Action, Focus},
    page::lines::live::{Fact, Weight},
};
use lh_front::{Line, line::Style};

impl App {
    pub(super) fn start(&self, width: usize) -> Option<Fact> {
        let mirror = &self.view.mirror;
        let known = mirror.want(false).is_none() && !mirror.glance.model.is_empty();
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

        let mut lines = Line::new(Style::Muted, &keys.join(" · ")).wrap(width);

        for shell in &mirror.glance.shells {
            let runs = format!(
                "{} runs commands as `{}`",
                shell.name,
                shell.launcher.line()
            );

            lines.extend(Line::new(Style::Muted, &runs).wrap(width));
        }

        // What the conversation will be told it has, and what the person
        // turned off of it.
        let glance = &mirror.glance;
        let labels = [("mcp", "mcp servers"), ("agent", "agent profiles")];

        for (tool, label) in labels {
            let held = glance.held.get(tool).map(Vec::as_slice).unwrap_or_default();
            let is_off =
                |name: &&String| glance.off.get(tool).is_some_and(|off| off.contains(*name));
            let (off, on): (Vec<_>, Vec<_>) = held.iter().partition(is_off);

            if held.is_empty() {
                continue;
            }

            let names = |names: Vec<&String>| match names.as_slice() {
                [] => "none".to_owned(),
                names => names
                    .iter()
                    .map(|name| name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let mut has = format!("{label}: {}", names(on));

            if !off.is_empty() {
                has += &format!(" · off: {}", names(off));
            }

            lines.extend(Line::new(Style::Muted, &has).wrap(width));
        }

        Some(Fact::new(Weight::Aside, lines))
    }
}
