//! The draft's border: at its left where the person is, at its right what
//! sending or the next key does, or else what the session runs on.
use super::{App, keys};
use crate::{
    command::{Action, Focus, Way},
    page::{self, Zoom},
};
use lh_core::model::Effort;
use lh_front::{Line, line::Style, width::columns};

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

        // A draft that is the shell: what sending it does, also when its
        // first line is out of sight.
        if keys::launcher(draft).is_some() {
            let send = chord(Action::Send, Focus::Composer).unwrap_or_default();

            return Some(vec![
                format!("{send} sets the shell"),
                "a word a line".into(),
            ]);
        }

        // A draft that names files: they go with it.
        let files = self.mentioned(draft).len();

        (files > 0).then(|| vec![format!("sends {} along", page::count(files, "file"))])
    }

    /// What the session runs on, and how the history is shown when that
    /// is not the usual way: it is why it looks as it does.
    fn runs(&self) -> Vec<String> {
        let glance = &self.view.mirror.glance;

        if glance.model.is_empty() {
            return Vec::new();
        }

        let zoom = match self.zoom {
            Zoom::Steps => None,
            zoom => Some(zoom.name().to_owned()),
        };

        // The effort, when the person or the profile chose one.
        let effort = glance.effort.filter(|effort| *effort != Effort::Default);
        let effort = effort.map(|effort| effort.label().to_owned());

        let runs = [glance.profile.clone(), glance.model.clone()];

        zoom.into_iter().chain(runs).chain(effort).collect()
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
