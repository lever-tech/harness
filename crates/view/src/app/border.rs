//! The draft's border: at its left where the person is, then what the
//! session has spent and how full its context is; at its right what sending
//! or the next key does, or else what the session runs on.
use super::App;
use crate::{
    command::{Action, Focus},
    composer_paint::left_room,
    page::{self, Zoom, lines::live::Live},
};
use lh_front::{
    Line,
    border::Part,
    line::{Style, safe},
    width::columns,
};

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

    /// What the border says at its right: the answers or draft state where
    /// there are any, followed by phase and profile details in muted style
    /// when width allows.
    fn right(&self, identity: &Line, width: usize) -> Line {
        let live = Live::new(&self.view.mirror, self.view.mirror.status_ms());
        let phase = live.phase(self.now_ms);
        let room = width.saturating_sub(columns(&identity.text()) + 1);

        let mut muted: Vec<(Style, String)> = phase
            .iter()
            .cloned()
            .map(|text| (Style::Muted, text))
            .collect();
        muted.extend(self.runs().into_iter().map(|text| (Style::Muted, text)));

        // The answers take priority over identity: they are what the person is
        // to do next, and muted phase/runs follow when space allows.
        if let Some((style, does)) = self.does() {
            let mut parts: Vec<(Style, String)> =
                does.into_iter().map(|text| (style, text)).collect();
            let does_len = parts.len();
            let does_fit = fitting(&parts, width).max(1);

            if does_fit < does_len {
                return badge(&parts[..does_fit]);
            }

            // Phase may use remaining full width; profile details only use room
            // left beside identity so the session name is not pushed out.
            let mut rest = muted.into_iter();
            if phase.is_some()
                && let Some(phase_part) = rest.next()
            {
                parts.push(phase_part);
                if columns(&badge(&parts).text()) > width {
                    parts.pop();
                    return badge(&parts);
                }
            }

            for part in rest {
                parts.push(part);
                if columns(&badge(&parts).text()) > room {
                    parts.pop();
                    break;
                }
            }

            return badge(&parts);
        }

        // Work already appears in history. Its phase takes precedence over
        // profile details, which keep their usual space when they fit.
        let has_phase = usize::from(phase.is_some());

        badge(&muted[..fitting(&muted, room).max(has_phase)])
    }

    /// What the next key or sending the draft does, where that is not
    /// plain: the most telling part first, with its emphasis style.
    fn does(&self) -> Option<(Style, Vec<String>)> {
        let chord = |action, focus| self.chord(action, focus);
        let draft = self.view.composer.text();

        if self.focus() == Focus::Question {
            let later = if self.review.is_some() {
                "close"
            } else {
                "later"
            };
            let answers = [
                (Action::Allow, "allow"),
                (Action::Deny, "deny"),
                (Action::Later, later),
            ];
            let keys: Vec<_> = answers
                .iter()
                .filter_map(|(action, word)| {
                    let key = chord(*action, Focus::Question)?;

                    Some(format!("{key} {word}"))
                })
                .collect();

            return (!keys.is_empty()).then_some((Style::Ask, keys));
        }

        // A question can still be waiting without having the keys.
        let deferred = self.queued().len();
        if deferred > 0 {
            let label = match deferred {
                1 => "approval deferred".into(),
                n => format!("approval deferred ({n})"),
            };

            return Some((Style::Ask, vec![label]));
        }

        // A draft that names files: they go with it.
        let files = self.mentioned(draft).len();

        (files > 0).then(|| {
            (
                Style::Muted,
                vec![format!("sends {} along", page::count(files, "file"))],
            )
        })
    }

    /// What the border says of the session at its right, each part the file
    /// lists that has something to say, plus staged mid-turn changes.
    fn runs(&self) -> Vec<String> {
        let glance = &self.view.mirror.glance;
        let pending = &self.view.mirror.runtime.pending;

        let says = |part: &Part| match part {
            Part::Zoom => (self.zoom != Zoom::Steps).then(|| self.zoom.name().to_owned()),
            Part::Profile => crate::profile_status(&self.view.mirror),
            Part::Model => (!glance.model.is_empty()).then(|| glance.model.clone()),
            Part::Effort => crate::effort_status(&self.view.mirror),
            Part::Cache => self.cache(),
        };

        let mut parts = Vec::new();
        if pending.compact {
            parts.push("compacting next".into());
        }
        parts.extend(self.origin.border.iter().filter_map(says));
        let shows_profile = self.origin.border.contains(&Part::Profile);
        let shows_effort = self.origin.border.contains(&Part::Effort);
        if crate::has_unshown_pending_settings(&self.view.mirror, shows_profile, shows_effort) {
            parts.push("settings pending".into());
        }
        parts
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
fn fitting(parts: &[(Style, String)], width: usize) -> usize {
    (1..=parts.len())
        .take_while(|count| columns(&badge(&parts[..*count]).text()) <= width)
        .count()
}

/// The parts as they stand on the border, and nothing for none.
fn badge(parts: &[(Style, String)]) -> Line {
    if parts.is_empty() {
        return Line::default();
    }

    let mut line = Line::default();
    let mut style = parts[0].0;
    let mut text = format!(" {}", safe(&parts[0].1));

    for (next_style, part) in &parts[1..] {
        let part = safe(part);

        if *next_style == style {
            text.push_str(" · ");
            text.push_str(&part);
        } else {
            line = line.and(style, text);
            style = *next_style;
            text = format!(" · {part}");
        }
    }

    text.push(' ');
    line.and(style, text).and(Style::Chrome, "─".into())
}
