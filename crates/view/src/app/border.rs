//! The draft's border: at its left where the person is, then what the
//! session has spent and how full its context is; at its right what sending
//! or the next key does, or else what the session runs on.
use super::App;
use crate::{
    command::{Action, Focus},
    composer_paint::left_room,
    page::{self, Zoom, lines::live::Live},
};
use lh_front::{Line, border::Part, line::Style, width::columns};

impl App {
    /// What stands on the border, in the order the columns go: what the
    /// next key does comes before where the person is, and that before what
    /// the session runs on, the left's cost and context, and its counts.
    /// Every piece of the left is said whole or not at all; the first
    /// answer stands even cut, and an identity too long for the width keeps
    /// its mark.
    pub(super) fn badges(&self, waiting: usize) -> (Line, Line) {
        let width = usize::from(self.width);
        let identity = self.identity();
        let right = self.right(&identity, width);

        (
            self.left(identity, waiting, left_room(width, &right)),
            right,
        )
    }

    /// What the border says at its right: the answers where there are any,
    /// else the parts the file lists that fit after the identity.
    fn right(&self, identity: &Line, width: usize) -> Line {
        let live = Live::new(&self.view.mirror, self.view.mirror.status_ms());
        let phase = live.phase(self.now_ms);

        // The answers take the whole width: they are what the person is to
        // do next, and the left keeps what their room holds whole.
        if let Some(mut does) = self.does() {
            does.extend(phase);
            // The first part is said even where it has to be cut.
            let parts = fitting(&does, width).max(1);

            return badge(Style::Ask, &does[..parts]);
        }

        // Work already appears in history. Its phase takes precedence over
        // profile details, which keep their usual space when they fit.
        let room = width.saturating_sub(columns(&identity.text()) + 1);
        let has_phase = usize::from(phase.is_some());
        let mut runs: Vec<String> = phase.into_iter().collect();
        runs.extend(self.runs());

        badge(Style::Muted, &runs[..fitting(&runs, room).max(has_phase)])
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

        // A question can still be waiting without having the keys: the
        // key that reads it whole is said with it, where it fits.
        let deferred = self.queued().len();
        if deferred > 0 {
            let label = match deferred {
                1 => "approval deferred".into(),
                n => format!("approval deferred ({n})"),
            };
            let mut waiting = vec![label];

            if let Some(key) = chord(Action::Review, self.focus()) {
                waiting.push(format!("{key} review"));
            }

            return Some(waiting);
        }

        // A draft that names files: they go with it.
        let files = self.mentioned(draft).len();

        (files > 0).then(|| vec![format!("sends {} along", page::count(files, "file"))])
    }

    /// What the border says of the session at its right, each part the file
    /// lists that has something to say. As a file that says nothing has it:
    /// what the session runs on, which is its profile, naming the model.
    fn runs(&self) -> Vec<String> {
        let glance = &self.view.mirror.glance;

        let says = |part: &Part| match part {
            Part::Zoom => (self.zoom != Zoom::Steps).then(|| self.zoom.name().to_owned()),
            Part::Profile => (!glance.profile.is_empty()).then(|| glance.profile.clone()),
            Part::Model => (!glance.model.is_empty()).then(|| glance.model.clone()),

            Part::Effort => glance.effort.map(|effort| effort.label().to_owned()),

            Part::Cache => self.cache(),
        };

        self.origin.border.iter().filter_map(says).collect()
    }

    /// For how long the provider still has the context, to the minute, or
    /// that it has let go and what the next request costs for it.
    fn cache(&self) -> Option<String> {
        crate::cache_warmth(&self.view.mirror, self.wall_ms())
    }

    /// For how long the provider still has the context: nothing once it
    /// has let go.
    fn held_ms(&self) -> Option<u64> {
        crate::cache_held_ms(&self.view.mirror, self.wall_ms())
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
        return Line::default();
    }

    Line::new(style, &format!(" {} ", parts.join(" · "))).and(Style::Chrome, "─".into())
}
