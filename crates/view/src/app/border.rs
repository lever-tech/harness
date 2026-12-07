//! The draft's border: at its left where the person is, then what the
//! session has spent and how full its context is; at its right what the
//! session runs on, and in the last slot what the next key does.
use super::App;
use crate::{
    command::{Action, Focus},
    composer_paint::left_room,
    page::{self, Zoom, lines::live::Live},
};
use lh_front::{
    Line,
    border::Part,
    line::{Style, safe_borrowed},
    width::columns,
};

impl App {
    /// What stands on the border, in the order the columns go: where the
    /// person is, then the left's cost, context and counts, and at the right
    /// what the session runs on before the one slot that says what the next
    /// key does. Every piece of the left is said whole or not at all; the
    /// first answer stands even cut, and an identity too long for the width
    /// keeps its mark.
    pub(super) fn badges(&self, waiting: usize) -> (Line, Line) {
        let width = usize::from(self.width);
        let identity = self.identity();
        let right = self.right(&identity, width);

        (
            self.left(identity, waiting, left_room(width, &right)),
            right,
        )
    }

    /// What the border says at its right: phase and what the session runs on
    /// in muted style, then the answers or the draft state, which hold the
    /// rightmost slot so that their place never moves.
    fn right(&self, identity: &Line, width: usize) -> Line {
        let live = Live::new(&self.view.mirror, self.view.mirror.status_ms());
        let phase = live.phase(self.now_ms);
        let room = width.saturating_sub(columns(&identity.text()) + 1);

        // The action is what the person reads to answer, so it is placed
        // before anything beside it gives way: the rest of the right is
        // built in front of the columns it keeps, and never over them.
        let (style, words) = self.does().unwrap_or((Style::Muted, Vec::new()));
        let mut action: Vec<(Style, String)> =
            words.into_iter().map(|word| (style, word)).collect();
        let kept = fitting(&action, width).max(1);

        action.truncate(kept);
        // The badge starts with the space that keeps the rule off its first
        // word and ends with the space that keeps its last word off the edge.
        // When `action` is non-empty, `held` already carries that trailing
        // space; otherwise `head` carries it.
        let held = columns(&badge(&action).text());
        let tail = usize::from(action.is_empty());
        let mut head: Vec<(Style, String)> = Vec::new();

        // Phase takes what the action leaves of the whole width, and stands
        // even when nothing else does: it is the one word that says the
        // session is alive.
        let phase_fits = match phase {
            None => true,
            Some(phase) => {
                head.push((Style::Muted, phase));
                let fits = columns(&joined(&head).text()) + tail + held <= width;

                if !fits {
                    head.pop();
                }
                fits
            }
        };

        // What the session runs on keeps out of the identity's way, and is
        // said only where the phase beside it is.
        if phase_fits {
            for part in self.runs() {
                head.push((Style::Muted, part));
                if columns(&joined(&head).text()) + tail + held > room {
                    head.pop();
                    break;
                }
            }
        }

        head.extend(action);
        badge(&head)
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

/// The parts joined with a leading space before each, without the trailing
/// edge space.
fn joined(parts: &[(Style, String)]) -> Line {
    let mut line = Line::default();

    for (style, part) in parts {
        let shown = safe_borrowed(part);

        line = line.and(*style, format!(" {shown}"));
    }

    line
}

/// The parts as they stand on the border, one space between them, one before
/// the first, and one after the last, and nothing for none. The first space
/// keeps the rule from touching a word of the badge; the last keeps the badge
/// off the screen's right edge. A change of style is a boundary of its own,
/// so no cell is spent on naming one.
fn badge(parts: &[(Style, String)]) -> Line {
    let mut line = joined(parts);

    if !parts.is_empty() {
        line = line.and(Style::Muted, " ".into());
    }

    line
}
