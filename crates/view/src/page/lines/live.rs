//! Pending consent and faults for the header, and phase for the border.
use super::{calls, format};
use crate::spinner;
use lh_core::{
    conversation::Call,
    status::{Phase, Status},
    value::{Kind as Shape, Load},
};
use lh_front::{Line, line::Style, width::columns};
use lh_session::{client::Mirror, history::Called};

/// How much a fact matters where the rows are few: the first keeps its
/// rows the longest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weight {
    /// What waits on the person's answer.
    Asked,
    /// What the client says of what they just did.
    Told,
    /// What went wrong.
    Wrong,
    /// What is good to know and can be done without.
    Aside,
}

/// One detail that should remain in sight even when history scrolls.
pub struct Fact {
    pub weight: Weight,
    pub lines: Vec<Line>,
}

impl Fact {
    pub fn new(weight: Weight, lines: Vec<Line>) -> Self {
        Self { weight, lines }
    }
}

/// One waiting approval to display: either the shown session's own or a
/// descendant agent's surfaced in its ancestor's queue.
pub(crate) struct Waiting<'a> {
    pub(crate) call_id: &'a str,
    pub(crate) call: Option<&'a Call>,
    pub(crate) why: &'a str,
    pub(crate) loads: &'a [Load],
    /// Relative path beneath the shown session, or `None` for the shown
    /// session itself.
    pub(crate) from: Option<&'a str>,
    /// Number of active (un-deferred) approvals in this queue; shown as
    /// `(1/N)` when greater than 1.
    pub(crate) total: usize,
}

/// The facts in the rows they may have, in the order given. What must be
/// read takes up to `most` rows, the heaviest first; an aside only what is
/// then left of `calm`. A fact that loses rows ends in a mark, and
/// one that must be read in their count.
pub fn fit(mut facts: Vec<Fact>, width: usize, most: usize, calm: usize) -> Vec<Line> {
    let mut order: Vec<usize> = (0..facts.len()).collect();
    order.sort_by_key(|at| facts[*at].weight);

    let mut used = 0;

    for at in order {
        let fact = &mut facts[at];
        let most = match fact.weight {
            Weight::Aside => calm.min(most),
            _ => most,
        };
        let room = most.saturating_sub(used);

        if fact.lines.len() > room {
            // How much of an aside is not shown is not worth its columns.
            let more = match fact.weight {
                Weight::Aside => None,
                _ => Some(fact.lines.len() - room),
            };
            fact.lines.truncate(room);

            if let Some(last) = fact.lines.pop() {
                fact.lines.push(cut(last, more, width));
            }
        }
        used += fact.lines.len();
    }

    facts.into_iter().flat_map(|fact| fact.lines).collect()
}

/// A fact's last row that shows, marked as not its end, with how many
/// rows do not show where that is said and has room.
fn cut(last: Line, more: Option<usize>, width: usize) -> Line {
    let counted = more.map(|more| format!("… +{more}"));
    let mark = counted
        .filter(|counted| columns(counted) < width)
        .unwrap_or_else(|| "…".into());
    let room = width.saturating_sub(columns(&mark));

    last.clip(room).and(Style::Muted, mark)
}

/// An owner's live facts anchored to the client's monotonic observation time.
pub struct Live<'a> {
    mirror: &'a Mirror,
    at_ms: u64,
}

impl<'a> Live<'a> {
    pub fn new(mirror: &'a Mirror, at_ms: u64) -> Self {
        Self { mirror, at_ms }
    }

    /// Faults and questions that need their own rows at the top.
    pub fn facts(&self, width: usize) -> Vec<Fact> {
        let waiting = self.mirror.question.as_ref().map(|question| Waiting {
            call_id: &question.call,
            call: self
                .mirror
                .history()
                .waiting(&question.call)
                .map(Called::call),
            why: &question.why,
            loads: &question.loads,
            from: None,
            total: 1,
        });

        self.facts_with(width, waiting.as_ref())
    }

    /// Faults and the supplied waiting approval, if any.
    pub(crate) fn facts_with(&self, width: usize, waiting: Option<&Waiting<'_>>) -> Vec<Fact> {
        let mut facts: Vec<Fact> = self.fault(width).into_iter().collect();
        let mut next = 0;
        let mut fact = |weight, text: &str, style| {
            facts.push(Fact::new(
                weight,
                format::text(text, style, width, &mut next),
            ));
        };

        if let Some(waiting) = waiting {
            // Until the call's record is here, the status has its beginning.
            let asked = waiting.call.map(calls::asked_call);
            let status_call = waiting
                .from
                .is_none()
                .then(|| {
                    self.mirror
                        .status
                        .as_ref()
                        .and_then(|status| status.call.as_deref())
                })
                .flatten();
            let label = asked.as_deref().or(status_call).unwrap_or(waiting.call_id);

            let prefix = if waiting.total > 1 {
                format!("allow (1/{})?", waiting.total)
            } else {
                "allow?".into()
            };
            let headline = match waiting.from {
                Some(from) => format!("{prefix} {from} · {label}"),
                None => format!("{prefix} {label}"),
            };

            fact(Weight::Asked, &headline, Style::Ask);
            fact(Weight::Aside, waiting.why, Style::Muted);
        }

        facts
    }

    /// A fault is independent of the question being reviewed.
    pub(crate) fn fault(&self, width: usize) -> Option<Fact> {
        let fault = self.mirror.fault.as_ref()?;
        let mut next = 0;
        let lines = format::text(&format!("fault · {fault}"), Style::Fault, width, &mut next);

        Some(Fact::new(Weight::Wrong, lines))
    }

    /// The pieces of a waiting request in display order, each with its style.
    fn review_parts(waiting: &Waiting<'_>) -> Vec<(Style, String)> {
        let mut title = match waiting.call {
            Some(call) => format!("tool · {}", call.function.name),
            None => format!("approval · {}", waiting.call_id),
        };
        if let Some(from) = waiting.from {
            title.push_str(&format!(" · {from}"));
        }
        if waiting.total > 1 {
            title.push_str(&format!(" (1/{})", waiting.total));
        }

        let mut parts = vec![(Style::Ask, title), (Style::Muted, waiting.why.to_owned())];

        match waiting.call {
            Some(call) => parts.push((Style::Text, calls::review_call(call))),

            // Nothing recorded yet: the request itself will stand here when
            // the session writes it, and is not guessed at before.
            None => parts.push((
                Style::Muted,
                "the request is not in the session's records yet".into(),
            )),
        }

        for load in waiting.loads {
            parts.push((Style::Muted, given(load)));
        }

        parts
    }

    /// The whole of what waits on the person: the call as it was recorded,
    /// formatted for reading, why it is asked, and every input it would be
    /// given. A call whose record is not here yet says so rather than nothing:
    /// what is not read is not what was asked.
    pub(crate) fn review(waiting: &Waiting<'_>, width: usize) -> Vec<Line> {
        let mut next = 0;
        Self::review_parts(waiting)
            .into_iter()
            .flat_map(|(style, text)| format::text(&text, style, width, &mut next))
            .collect()
    }

    /// The whole of what waits on the person as plain text, for reading in an
    /// external editor.
    pub(crate) fn review_text(waiting: &Waiting<'_>) -> String {
        let lines: Vec<String> = Self::review_parts(waiting)
            .into_iter()
            .map(|(_, text)| text)
            .collect();

        lines.join(
            "
",
        )
    }

    /// The phase in the composer border. Approval already has its own controls.
    pub fn phase(&self, now_ms: u64) -> Option<String> {
        let status = self.mirror.status.as_ref()?;
        if status.phase == Phase::Approval || self.mirror.question.is_some() {
            return None;
        }
        let delta = now_ms.saturating_sub(self.at_ms);
        if let Some((attempt, left)) = retry_time(status, delta) {
            return Some(format!("retry {attempt} in {}s", left.div_ceil(1000)));
        }

        let word = phase_label(status.phase);

        Some(if phase_active(status.phase) {
            format!("{} {word}", spinner::frame(now_ms))
        } else {
            word.into()
        })
    }

    /// The next animation frame or retry countdown change.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        let status = self.mirror.status.as_ref()?;
        if self.mirror.question.is_some() {
            return None;
        }
        if phase_active(status.phase) {
            return spinner::due(now_ms);
        }

        let delta = now_ms.saturating_sub(self.at_ms);
        let (_, left) = retry_time(status, delta)?;

        (left > 0)
            .then(|| (left - 1) % 1000 + 1)
            .and_then(|change| now_ms.checked_add(change))
    }
}

/// Formats one frozen input a call would be given: slot, source name, size,
/// kind, and optional media/line/partial facts.
pub fn format_load(load: &Load) -> String {
    let value = &load.value;
    let kind = match value.kind {
        Shape::Bytes => "bytes",
        Shape::Json => "json",
    };
    let mut says = format!("{} ← {} · {} {kind}", load.slot, load.name, value.bytes);

    if let Some(media) = &value.media {
        says.push_str(&format!(" · {media}"));
    }
    if let Some(lines) = value.lines {
        says.push_str(&format!(" · {lines} lines"));
    }
    if value.partial {
        says.push_str(" · partial");
    }

    says
}

/// Human-facing label for a running turn phase.
pub fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Requested => "request",
        Phase::Generating => "writing",
        phase => phase.label(),
    }
}

/// Whether `phase` represents active ongoing work (animates a spinner).
pub fn phase_active(phase: Phase) -> bool {
    !matches!(
        phase,
        Phase::Approval | Phase::Retrying | Phase::Offline | Phase::Queued
    )
}

fn given(load: &Load) -> String {
    format!("given · {}", format_load(load))
}

fn retry_time(status: &Status, delta: u64) -> Option<(u32, u64)> {
    let retry = status.retry.as_ref()?;

    Some((retry.attempt, retry.in_ms.saturating_sub(delta)))
}
