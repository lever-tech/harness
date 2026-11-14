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

        Some(Fact::new(Weight::Aside, lines))
    }
}
