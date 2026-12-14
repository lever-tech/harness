//! The draft's border, the status bar: at its left the session's name and
//! what the file lists for it, at its right what the file lists there, and in
//! the last slot what the next key does.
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
    /// What stands on the border, in the order the columns go: the session's
    /// name and the left's parts, then the right's parts before the one slot
    /// that says what the next key does. Every part is said whole or not at
    /// all, the right first, so the left gives way to what the right keeps;
    /// the first answer stands even cut, and an identity too long for the
    /// width keeps its mark.
    pub(super) fn badges(&self, waiting: usize) -> (Line, Line) {
        let width = usize::from(self.width);

        if self.framed(waiting) {
            let (left, right) = self.parts(waiting, width);
            let inner = width.saturating_sub(edges(&left, &right));
            let (left, right) = self.parts(waiting, inner);

            return frame(left, right);
        }

        self.parts(waiting, width)
    }

    /// Whether the border has a rule and a space beside each side that says
    /// something. They stay while the row says what it says without them, and
    /// give way to the text where they would cost a word of it.
    pub(super) fn framed(&self, waiting: usize) -> bool {
        let width = usize::from(self.width);
        let (left, right) = self.parts(waiting, width);
        let Some(inner) = width.checked_sub(edges(&left, &right)) else {
            return false;
        };
        let (kept_left, kept_right) = self.parts(waiting, inner);

        // Each side keeps its whole text in `inner`, and a rule stands between
        // the two. A side that says nothing has no edge, so `inner` is what
        // the edges leave of the width.
        kept_left.text() == left.text()
            && kept_right.text() == right.text()
            && columns(&kept_left.text()) + columns(&kept_right.text()) < inner
    }

    /// What stands on the border in `width` columns, without its ends. The
    /// right is placed first, the action slot before anything of it, and the
    /// left takes what the right leaves.
    fn parts(&self, waiting: usize, width: usize) -> (Line, Line) {
        let identity = self.identity();
        let room = width.saturating_sub(columns(&identity.text()) + 1);
        let right = self.right(room, self.action(width), waiting);
        let left = self.left(
            identity,
            self.side(&self.origin.status.left, waiting, true),
            left_room(width, &right),
        );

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

    /// The answers or the draft state, which hold the rightmost slot so that
    /// their place never moves: placed before anything beside them gives
    /// way, and the first of them kept even when it is cut.
    fn action(&self, width: usize) -> Vec<(Style, String)> {
        let (style, words) = self.does().unwrap_or((Style::Muted, Vec::new()));
        let mut action: Vec<(Style, String)> =
            words.into_iter().map(|word| (style, word)).collect();
        let kept = fitting(&action, width).max(1);

        action.truncate(kept);
        action
    }

    /// What the border says at its right: the right's parts that fit `room`
    /// beside the identity, then the action.
    fn right(&self, room: usize, action: Vec<(Style, String)>, waiting: usize) -> Line {
        let held = columns(&badge(&action).text());
        let mut head: Vec<(Style, String)> = Vec::new();

        for (style, text) in self.side(&self.origin.status.right, waiting, false) {
            head.push((style, text.trim_end().to_owned()));
            if columns(&badge(&head).text()) + held > room {
                head.pop();
                break;
            }
        }

        head.extend(action);
        badge(&head)
    }

    /// What `parts` say, each that has something to say, as pieces that end
    /// in the space that parts them from the next. The left also says a
    /// compaction or settings staged for the next turn, after the phase.
    fn side(&self, parts: &[Part], waiting: usize, left: bool) -> Vec<(Style, String)> {
        let mut said = Vec::new();

        for part in parts {
            if let Some((style, text)) = self.piece(*part, waiting) {
                said.push((style, format!("{text} ")));
            }
            if left && *part == Part::Phase {
                said.extend(
                    self.staged()
                        .into_iter()
                        .map(|text| (Style::Muted, format!("{text} "))),
                );
            }
        }
        if left && !parts.contains(&Part::Phase) {
            said.extend(
                self.staged()
                    .into_iter()
                    .map(|text| (Style::Muted, format!("{text} "))),
            );
        }
        said
    }

    /// What a turn has staged for the next: a compaction, and settings the
    /// bar says nothing of.
    fn staged(&self) -> Vec<String> {
        let mut staged = Vec::new();

        if self.view.mirror.runtime.pending.compact {
            staged.push("compacting next".into());
        }
        if crate::has_unshown_pending_settings(
            &self.view.mirror,
            self.shows_profile(),
            self.shows_effort(),
        ) {
            staged.push("settings pending".into());
        }
        staged
    }

    /// What one part says, and nothing where it has nothing to say.
    fn piece(&self, part: Part, waiting: usize) -> Option<(Style, String)> {
        let muted = |text: Option<String>| text.map(|text| (Style::Muted, text));
        let mirror = &self.view.mirror;
        let tally = || self.tally();

        match part {
            Part::Phase => {
                let live = Live::new(mirror, mirror.status_ms());

                muted(live.phase(self.now_ms))
            }
            Part::Model => {
                muted((!mirror.glance.model.is_empty()).then(|| mirror.glance.model.clone()))
            }
            Part::Effort => muted(
                self.shows_effort()
                    .then(|| crate::effort_status(mirror))
                    .flatten(),
            ),
            Part::Profile => muted(
                self.shows_profile()
                    .then(|| crate::profile_status(mirror))
                    .flatten(),
            ),
            Part::Context => muted(crate::context(mirror)),
            Part::Cost => muted(tally().money),
            Part::Agents => {
                let agents = tally().agents;

                muted((agents > 0).then(|| format!("{} at work", page::count(agents, "agent"))))
            }
            Part::Asks => (waiting > 0).then(|| (Style::Ask, format!("{waiting} asks"))),
            Part::Running => {
                let running = tally().running;

                muted((running > 0).then(|| format!("{running} running")))
            }
            Part::Plan => {
                let plan = crate::limits(mirror, self.wall_ms())?;

                Some((plan.style, plan.text))
            }
            Part::Cache => muted(crate::cache_warmth(mirror, self.wall_ms())),
            Part::Zoom => muted((self.zoom != self.usual).then(|| self.zoom.name().to_owned())),
        }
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

    /// Whether the border says the profile: only where it lists another to
    /// choose. One profile is what every session of this owner runs, and the
    /// part would say the same thing on the thousandth day.
    pub(super) fn shows_profile(&self) -> bool {
        let listed = self.origin.status.has(Part::Profile);
        let many = self.listed_profiles().is_none_or(|profiles| profiles > 1);

        listed && many
    }

    /// Whether the border says the effort: only where the session offers
    /// another to run at.
    pub(super) fn shows_effort(&self) -> bool {
        let listed = self.origin.status.has(Part::Effort);
        let efforts = self.view.mirror.runtime.efforts.as_ref();
        let many = efforts.is_none_or(|efforts| efforts.len() > 1);

        listed && many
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

/// The columns the rules at the ends of the border take: a rule and a space
/// beside each side that says something, and none beside one that says
/// nothing.
fn edges(left: &Line, right: &Line) -> usize {
    let said = [left, right]
        .iter()
        .filter(|side| !side.text().is_empty())
        .count();

    EDGE * said
}

/// The border with a rule and a space beside each side that says something:
/// `─ ` before the left and ` ─` after the right. A side that says nothing has
/// no edge, so the fill runs to the end of the row.
fn frame(left: Line, right: Line) -> (Line, Line) {
    let mut head = match left.text().is_empty() {
        true => Line::default(),
        false => Line::new(Style::Chrome, "─ "),
    };
    head.spans.extend(left.spans);

    let tail = match right.text().is_empty() {
        true => right,
        false => right.and(Style::Chrome, " ─".into()),
    };

    (head, tail)
}
