//! Pending consent and faults for the header, and phase for the border.
use super::{calls, format};
use crate::spinner;
use lh_core::{
    status::{Phase, Status},
    value::{Kind as Shape, Load},
};
use lh_front::{Line, line::Style, width::columns};
use lh_session::protocol::Mirror;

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
        let mut facts: Vec<Fact> = self.fault(width).into_iter().collect();
        let mut fact = |weight, text: &str, style| {
            facts.push(Fact::new(weight, format::text(text, style, width)));
        };

        if let Some(question) = &self.mirror.question {
            // Until the call's record is here, the status has its beginning.
            let asked = self
                .mirror
                .history()
                .waiting(&question.call)
                .map(calls::asked);
            let label = self
                .mirror
                .status
                .as_ref()
                .and_then(|status| status.call.as_deref());
            let label = asked.as_deref().or(label).unwrap_or(&question.call);

            fact(Weight::Asked, &format!("allow? {label}"), Style::Ask);
            fact(Weight::Aside, &question.why, Style::Muted);
        }

        facts
    }

    /// A fault is independent of the question being reviewed.
    pub(crate) fn fault(&self, width: usize) -> Option<Fact> {
        let fault = self.mirror.fault.as_ref()?;
        let lines = format::text(&format!("fault · {fault}"), Style::Fault, width);

        Some(Fact::new(Weight::Wrong, lines))
    }

    /// The whole of what waits on the person: the call as it was recorded,
    /// with its arguments as they were written, why it is asked, and every
    /// input it would be given. A call whose record is not here yet says so
    /// rather than nothing: what is not read is not what was asked.
    pub(crate) fn review(mirror: &Mirror, width: usize) -> Vec<Line> {
        let Some(question) = &mirror.question else {
            return Vec::new();
        };

        let asked = mirror.history().waiting(&question.call);
        let title = match asked {
            Some(called) => format!("tool · {}", called.call().function.name),
            None => format!("approval · {}", question.call),
        };
        let mut lines = format::text(&title, Style::Ask, width);

        lines.extend(format::text(&question.why, Style::Muted, width));

        match asked {
            Some(called) => {
                lines.extend(format::text(&calls::review(called), Style::Text, width));
            }

            // Nothing recorded yet: the request itself will stand here when
            // the session writes it, and is not guessed at before.
            None => lines.extend(format::text(
                "the request is not in the session's records yet",
                Style::Muted,
                width,
            )),
        }

        for load in &question.loads {
            lines.extend(format::text(&given(load), Style::Muted, width));
        }

        lines
    }

    /// The whole of what waits on the person as plain text, for reading in an
    /// external editor.
    pub(crate) fn review_text(mirror: &Mirror) -> Option<String> {
        let question = mirror.question.as_ref()?;
        let asked = mirror.history().waiting(&question.call);
        let title = match asked {
            Some(called) => format!("tool · {}", called.call().function.name),
            None => format!("approval · {}", question.call),
        };
        let mut parts = vec![title, question.why.clone()];

        match asked {
            Some(called) => parts.push(calls::review(called)),
            None => parts.push("the request is not in the session's records yet".into()),
        }

        for load in &question.loads {
            parts.push(given(load));
        }

        Some(parts.join("\n"))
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

        let word = match status.phase {
            Phase::Requested => "request",
            Phase::Generating => "writing",
            phase => phase.label(),
        };

        Some(if animates(status.phase) {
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
        if animates(status.phase) {
            return spinner::due(now_ms);
        }

        let delta = now_ms.saturating_sub(self.at_ms);
        let (_, left) = retry_time(status, delta)?;

        (left > 0)
            .then(|| (left - 1) % 1000 + 1)
            .and_then(|change| now_ms.checked_add(change))
    }
}

/// One input a call would be given, frozen: the slot it fills, the name it
/// was given by, how much it is, and what the holder makes of it.
fn given(load: &Load) -> String {
    let value = &load.value;
    let kind = match value.kind {
        Shape::Bytes => "bytes",
        Shape::Json => "json",
    };
    let mut says = format!(
        "given · {} ← {} · {} {kind}",
        load.slot, load.name, value.bytes
    );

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

fn animates(phase: Phase) -> bool {
    !matches!(phase, Phase::Approval | Phase::Retrying | Phase::Queued)
}

fn retry_time(status: &Status, delta: u64) -> Option<(u32, u64)> {
    let retry = status.retry.as_ref()?;

    Some((retry.attempt, retry.in_ms.saturating_sub(delta)))
}
