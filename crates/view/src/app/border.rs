//! The draft's border: at its left where the person is, then what the
//! session has spent and how full its context is; at its right what the
//! session runs on, and in the last slot what the next key does.
use super::App;
use crate::{
    command::{Action, Focus},
    composer_paint::left_room,
    page::{self, lines::live::Live},
};
use lh_front::{
    Line,
    border::Part,
    line::{Style, safe_borrowed},
    width::columns,
};

/// The columns one side of a framed border takes: its rule and its space.
pub(super) const EDGE: usize = 2;

impl App {
    /// What stands on the border, in the order the columns go: where the
    /// person is, then the left's cost, context and counts, and at the right
    /// what the session runs on before the one slot that says what the next
    /// key does. Every piece of the left is said whole or not at all; the
    /// first answer stands even cut, and an identity too long for the width
    /// keeps its mark.
    ///
    /// What a plan has left is said after every piece, in the room none of
    /// them took: a reading never displaces a count or the frame.
    pub(super) fn badges(&self, waiting: usize) -> (Line, Line) {
        let width = usize::from(self.width);
        let plan = self.plan();

        if self.framed(waiting) {
            let (left, right) = self.parts(waiting, width.saturating_sub(2 * EDGE), plan);

            return frame(left, right);
        }

        self.parts(waiting, width, plan)
    }

    /// What the provider last said of the plan, as the border says it, and
    /// nothing at all where it says nothing.
    fn plan(&self) -> Option<(Style, String)> {
        let plan = crate::limits(&self.view.mirror, self.wall_ms())?;

        Some((plan.style, format!("{} ", plan.text)))
    }

    /// Whether the border has a rule and a space at either end. They stay
    /// while the row says what it says without them, and give way to the
    /// text where they would cost a word of it.
    pub(super) fn framed(&self, waiting: usize) -> bool {
        let width = usize::from(self.width);
        let Some(inner) = width.checked_sub(2 * EDGE) else {
            return false;
        };
        let (kept_left, kept_right) = self.parts(waiting, inner, None);
        let (left, right) = self.parts(waiting, width, None);

        // The frame's right end is always drawn, so the rule between the two
        // sides always stands: the texts and that rule fit `inner`.
        kept_left.text() == left.text()
            && kept_right.text() == right.text()
            && columns(&kept_left.text()) + columns(&kept_right.text()) < inner
    }

    /// What stands on the border in `width` columns, without its ends.
    fn parts(&self, waiting: usize, width: usize, plan: Option<(Style, String)>) -> (Line, Line) {
        let identity = self.identity();
        let right = self.right(&identity, width);
        let left = self.left(identity, waiting, left_room(width, &right), plan);

        // The status slot speaks over the right, in the room the right had
        // and the left gave up: nothing of the left changes for it, and no
        // row of the history is spent on it.
        let right = match self.saying() {
            Some((severity, text)) => severity.line(&text, self.slot_room(width, &left)),
            None => right,
        };

        (left, right)
    }

    /// The columns the status slot has beside `left`: one of them is the
    /// rule that stands between the two sides where both are said.
    fn slot_room(&self, width: usize, left: &Line) -> usize {
        width.saturating_sub(columns(&left.text()) + 1)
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
        let held = columns(&badge(&action).text());
        let mut head: Vec<(Style, String)> = Vec::new();

        // Phase takes what the action leaves of the whole width, and stands
        // even when nothing else does: it is the one word that says the
        // session is alive.
        let phase_fits = match phase {
            None => true,
            Some(phase) => {
                head.push((Style::Muted, phase));
                let fits = columns(&badge(&head).text()) + held <= width;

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
                if columns(&badge(&head).text()) + held > room {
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
            Part::Zoom => (self.zoom != self.usual).then(|| self.zoom.name().to_owned()),
            Part::Profile => match self.shows_profile() {
                true => crate::profile_status(&self.view.mirror),
                false => None,
            },
            Part::Model => (!glance.model.is_empty()).then(|| glance.model.clone()),
            Part::Effort => match self.shows_effort() {
                true => crate::effort_status(&self.view.mirror),
                false => None,
            },
            Part::Cache => self.cache(),
        };

        let mut parts = Vec::new();
        if pending.compact {
            parts.push("compacting next".into());
        }
        parts.extend(self.origin.border.iter().filter_map(says));
        if crate::has_unshown_pending_settings(
            &self.view.mirror,
            self.shows_profile(),
            self.shows_effort(),
        ) {
            parts.push("settings pending".into());
        }
        parts
    }

    /// Whether the border says the profile: only where it lists another to
    /// choose. One profile is what every session of this owner runs, and the
    /// part would say the same thing on the thousandth day.
    pub(super) fn shows_profile(&self) -> bool {
        let listed = self.origin.border.contains(&Part::Profile);
        let many = self.listed_profiles().is_none_or(|profiles| profiles > 1);

        listed && many
    }

    /// Whether the border says the effort: only where the session offers
    /// another to run at.
    pub(super) fn shows_effort(&self) -> bool {
        let listed = self.origin.border.contains(&Part::Effort);
        let efforts = self.view.mirror.runtime.efforts.as_ref();
        let many = efforts.is_none_or(|efforts| efforts.len() > 1);

        listed && many
    }

    /// For how long the provider still has the context, to the minute, or
    /// what the last request found of it, or that lh's countdown has run out
    /// and what the next request costs for it.
    fn cache(&self) -> Option<String> {
        crate::cache_warmth(&self.view.mirror, self.wall_ms())
    }

    /// When the border next changes with nothing happening: when the cache
    /// part says something else, where lh's countdown is what it goes by — a
    /// minute of a countdown, the end of the countdown a request that read
    /// nothing was counted at, and nothing past either — or when a plan's
    /// window resets, whichever comes first.
    pub(super) fn border_due(&self, now_ms: u64) -> Option<u64> {
        let cache = crate::cache_due_in(&self.view.mirror, self.wall_ms())
            .map(|in_ms| now_ms.saturating_add(in_ms));
        let reset = crate::next_reset(&self.view.mirror, self.wall_ms())
            .map(|left| now_ms.saturating_add(left));

        match (cache, reset) {
            (Some(cache), Some(reset)) => Some(cache.min(reset)),
            (due, None) | (None, due) => due,
        }
    }
}

/// How many of `parts`, from the first, `width` columns hold as a badge.
fn fitting(parts: &[(Style, String)], width: usize) -> usize {
    (1..=parts.len())
        .take_while(|count| columns(&badge(&parts[..*count]).text()) <= width)
        .count()
}

/// The parts as they stand on the border, a space before each, and nothing
/// for none. The space before the first keeps the rule off its word, and a
/// change of style is a boundary of its own, so no cell is spent on naming
/// one.
fn badge(parts: &[(Style, String)]) -> Line {
    let mut line = Line::default();

    for (style, part) in parts {
        let shown = safe_borrowed(part);

        line = line.and(*style, format!(" {shown}"));
    }

    line
}

/// The border with its rule and space at either end: `─ ` before the left
/// and ` ─` after the right.
fn frame(left: Line, right: Line) -> (Line, Line) {
    let mut head = Line::new(Style::Chrome, "─ ");
    head.spans.extend(left.spans);

    (head, right.and(Style::Chrome, " ─".into()))
}
