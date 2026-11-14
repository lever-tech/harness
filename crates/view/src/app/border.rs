//! The draft's border: at its left where the person is, at its right what
//! sending or the next key does, or else what the session runs on.
use super::App;
use crate::{
    command::{Action, Focus, Way},
    page::{self, Zoom},
};
use lh_core::{model::Effort, usage::dollars};
use lh_front::{
    Line,
    border::Part,
    line::{Style, tokens},
    width::columns,
};

impl App {
    /// What stands on the border. What the next key does comes before
    /// where the person is, and that before what the session runs on:
    /// each has the columns the one before it left, and says a part whole
    /// or not at all.
    pub(super) fn badges(&self, waiting: usize) -> (Line, Line) {
        let width = usize::from(self.width);
        let left = self.place(waiting);

        if let Some(does) = self.does() {
            // The first part is said even where it has to be cut.
            let parts = fitting(&does, width).max(1);

            return (left, badge(Style::Ask, &does[..parts]));
        }

        let runs = self.runs();
        let room = width.saturating_sub(columns(&left.text()));
        let parts = fitting(&runs, room);

        (left, badge(Style::Muted, &runs[..parts]))
    }

    /// What the next key or sending the draft does, where that is not
    /// plain: the most telling part first.
    fn does(&self) -> Option<Vec<String>> {
        let chord = |action, focus| self.chord(action, focus);
        let draft = self.view.composer.text();

        if self.focus() == Focus::Question {
            let answers = [
                (Action::Allow, "allow"),
                (Action::Deny, "deny"),
                (Action::Later, "later"),
            ];
            let keys = answers.iter().filter_map(|(action, word)| {
                let key = chord(*action, Focus::Question)?;

                Some(format!("{key} {word}"))
            });

            return Some(keys.collect());
        }

        // A question put off: how to come back to it.
        if self.view.question().is_some() {
            let key = chord(Action::Waiting(Way::On), self.view.base)?;

            return Some(vec![format!("{key} answer")]);
        }

        // A draft that names files: they go with it.
        let files = self.mentioned(draft).len();

        (files > 0).then(|| vec![format!("sends {} along", page::count(files, "file"))])
    }

    /// What the border says of the session, each part the file lists that
    /// has something to say. As a file that says nothing has them: how
    /// the history is shown when that is not the usual way, since it is
    /// why it looks as it does; what the session runs on; and what a
    /// person weighs before the next prompt.
    fn runs(&self) -> Vec<String> {
        let glance = &self.view.mirror.glance;

        if glance.model.is_empty() {
            return Vec::new();
        }

        let says = |part: &Part| match part {
            Part::Zoom => (self.zoom != Zoom::Steps).then(|| self.zoom.name().to_owned()),
            Part::Profile => Some(glance.profile.clone()),
            Part::Model => Some(glance.model.clone()),

            Part::Effort => {
                let chosen = glance.effort.filter(|effort| *effort != Effort::Default);

                chosen.map(|effort| effort.label().to_owned())
            }

            Part::Context => {
                let usage = glance.measured?;
                let counted = usage.prompt_tokens.saturating_add(usage.completion_tokens);

                Some(tokens(counted))
            }

            Part::Cache => self.cache(),
            Part::Cost => glance.usage.cost(),
        };

        self.origin.border.iter().filter_map(says).collect()
    }

    /// For how long the provider still has the context, to the minute, or
    /// that it has let go and what the next request costs for it.
    fn cache(&self) -> Option<String> {
        let held = self.held_ms()?;

        if held > 0 {
            return Some(format!("warm {}m", held.div_ceil(60_000)));
        }

        Some(match self.view.mirror.glance.cold_usd {
            Some(cost) => format!("cold {}", dollars(cost)),
            None => "cold".into(),
        })
    }

    /// For how long the provider still has the context: nothing once it
    /// has let go. `None` where nothing says: the model's record states no
    /// lifetime, no request was counted, or a turn is at work, whose
    /// requests keep the context there.
    fn held_ms(&self) -> Option<u64> {
        let view = &self.view;
        let glance = &view.mirror.glance;

        let counted = glance.measured.is_some() && glance.measured_ms > 0;
        if !counted || view.mirror.status.is_some() {
            return None;
        }

        let lifetime = glance.cache_ttl?.millis();
        let age = self.wall_ms().saturating_sub(glance.measured_ms);

        Some(lifetime.saturating_sub(age))
    }

    /// When the border next changes with nothing happening: when a minute
    /// of what the provider still holds is over.
    pub(super) fn border_due(&self, now_ms: u64) -> Option<u64> {
        let held = self.held_ms().filter(|held| *held > 0)?;

        Some(now_ms.saturating_add((held - 1) % 60_000 + 1))
    }
}

/// How many of `parts`, from the first, `width` columns hold as a badge.
fn fitting(parts: &[String], width: usize) -> usize {
    (1..=parts.len())
        .take_while(|count| columns(&badge(Style::Muted, &parts[..*count]).text()) <= width)
        .count()
}

/// The parts as they stand on the border, and nothing for none.
fn badge(style: Style, parts: &[String]) -> Line {
    if parts.is_empty() {
        return Line(Vec::new());
    }

    Line::new(style, &format!(" {} ", parts.join(" · "))).and(Style::Chrome, "─".into())
}
