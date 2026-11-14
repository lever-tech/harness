//! The always-visible status surface, separate from scrollable history.
use super::{calls, format};
use lh_core::status::{Phase, Status};
use lh_front::{Line, line::Style, width::columns};
use lh_session::protocol::{Mirror, Question};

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

/// One thing kept in sight between the history and the draft.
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
/// Replace this snapshot on owner updates, not on each timer repaint.
pub struct Live {
    status: Option<Status>,
    question: Option<Question>,
    /// What the question's call would do, whole, once its record is here.
    asked: Option<String>,
    fault: Option<String>,
    at_ms: u64,
}

impl Live {
    /// Capture live facts and when the client observed this status, without history layout.
    pub fn new(mirror: &Mirror, at_ms: u64) -> Self {
        let question = mirror.question.as_ref();
        let asked = question.and_then(|question| mirror.history().waiting(&question.call));

        Self {
            status: mirror.status.clone(),
            question: mirror.question.clone(),
            asked: asked.map(calls::source),
            fault: mirror.fault.clone(),
            at_ms,
        }
    }

    /// The fault, the question and the status at `now_ms`, each whole, in
    /// the order they are shown.
    pub fn facts(&self, now_ms: u64, width: usize) -> Vec<Fact> {
        let mut facts = Vec::new();
        let mut fact = |weight, text: &str, style| {
            facts.push(Fact::new(weight, format::text(text, style, width)));
        };

        if let Some(fault) = &self.fault {
            fact(Weight::Wrong, &format!("fault · {fault}"), Style::Fault);
        }

        if let Some(question) = &self.question {
            // Until the call's record is here, the status has its beginning.
            let label = self.status.as_ref();
            let label = label.and_then(|status| status.call.as_deref());
            let label = self.asked.as_deref().or(label).unwrap_or(&question.call);

            fact(Weight::Asked, &format!("allow? {label}"), Style::Ask);
            fact(Weight::Aside, &question.why, Style::Muted);
        }

        if let Some(status) = &self.status {
            let delta = now_ms.saturating_sub(self.at_ms);

            facts.push(Fact::new(Weight::Aside, status_lines(status, delta, width)));

            if self.question.is_none()
                && let Some(call) = &status.call
            {
                facts.push(Fact::new(
                    Weight::Aside,
                    format::text(call, Style::Muted, width),
                ));
            }
        }

        facts
    }

    /// When these lines next change with nothing happening: the clock in
    /// the status, or the spinner beside it.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        let status = self.status.as_ref()?;
        let delta = now_ms.saturating_sub(self.at_ms);

        let left = if quiet(status.phase) {
            // Whichever of the two ages turns a second over first.
            let second = |elapsed: u64| 1000 - elapsed.saturating_add(delta) % 1000;

            second(status.phase_elapsed_ms).min(second(status.turn_elapsed_ms))
        } else {
            FRAME_MS - delta % FRAME_MS
        };

        Some(now_ms.saturating_add(left))
    }
}

/// How long one frame of the spinner stays.
const FRAME_MS: u64 = 100;

/// A phase that waits on a person or a turn shows no spinner.
fn quiet(phase: Phase) -> bool {
    matches!(phase, Phase::Approval | Phase::Queued)
}

/// Count on from the owner's elapsed fields, never from its Unix start timestamp.
fn status_lines(status: &Status, delta: u64, width: usize) -> Vec<Line> {
    let phase_ms = status.phase_elapsed_ms.saturating_add(delta);
    let turn_ms = status.turn_elapsed_ms.saturating_add(delta);
    let phase = status.phase.label();
    let age = format::duration(phase_ms / 1000 * 1000, false);
    let mut facts = Vec::new();

    if quiet(status.phase) {
        facts.push(format!("{phase} {age}"));
    } else {
        let frames = ["⠋", "⠙", "⠹", "⠸"];
        let frame = frames[((delta / FRAME_MS) % frames.len() as u64) as usize];
        facts.push(format!("{frame} {phase} {age}"));
    }
    if let Some(retry) = &status.retry {
        let remaining = retry.in_ms.saturating_sub(delta).div_ceil(1000);
        facts.push(format!("retry {} in {remaining}s", retry.attempt));
    }
    facts.push(format!(
        "turn {}",
        format::duration(turn_ms / 1000 * 1000, false)
    ));

    format::text(&facts.join(" · "), Style::Muted, width)
}
