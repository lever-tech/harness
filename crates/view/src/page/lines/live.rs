//! Pending consent and faults for the header, and phase for the border.
use super::{calls, format};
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
    /// What went wrong.
    Wrong,
    /// What is good to know and can be done without.
    Aside,
}

/// What says a row above the history is the row it was.
///
/// A copy anchors to a name that a frame can say again: the fault is the
/// session's fault, an approval is the call it names, and the prompt pinned
/// above the history is a row of the history. A fact that comes or goes
/// leaves every other fact's name alone, so a drag that began before it did
/// still holds the text it took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Above {
    /// The session's fault.
    Fault,
    /// The headline of the approval that waits, by the call it names.
    Asked(u64),
    /// Why that approval is asked.
    Why(u64),
    /// The whole of what waits, open in the review.
    Review(u64),
    /// The prompt pinned above the history: one row of the history.
    Pinned(crate::page::Key),
}

impl Above {
    /// The name of a call's headline.
    pub fn call(call: &str) -> Self {
        Self::Asked(named(call))
    }

    /// The name of a call's reason.
    pub fn why(call: &str) -> Self {
        Self::Why(named(call))
    }

    /// The name of a call's review.
    pub fn review(call: &str) -> Self {
        Self::Review(named(call))
    }
}

/// A call's id as one number, by FNV-1a: the same id names the same fact in
/// every frame of it. Two ids of one hash would name one fact twice or two
/// once, which is a chance of one in `2^64` a pair — the price of a name
/// small enough to copy with every row a selection holds.
fn named(call: &str) -> u64 {
    let mut name: u64 = 0xcbf2_9ce4_8422_2325;

    for byte in call.as_bytes() {
        name ^= u64::from(*byte);
        name = name.wrapping_mul(0x0000_0100_0000_01b3);
    }

    name
}

/// One detail that should remain in sight even when history scrolls.
pub struct Fact {
    pub weight: Weight,
    /// What the fact is, and which one of it, so a copy of its rows holds them.
    pub band: Above,
    pub lines: Vec<Line>,
}

impl Fact {
    pub fn new(weight: Weight, band: Above, lines: Vec<Line>) -> Self {
        Self {
            weight,
            band,
            lines,
        }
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
pub fn fit(mut facts: Vec<Fact>, width: usize, most: usize, calm: usize) -> Vec<(Above, Line)> {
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

    facts
        .into_iter()
        .flat_map(|fact| fact.lines.into_iter().map(move |line| (fact.band, line)))
        .collect()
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
        // One fact counts its own rows from zero: what another fact does
        // cannot move the name of this one.
        let mut fact = |band, weight, text: &str, style| {
            let mut next = 0;
            facts.push(Fact::new(
                weight,
                band,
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

            fact(
                Above::call(waiting.call_id),
                Weight::Asked,
                &headline,
                Style::Ask,
            );
            fact(
                Above::why(waiting.call_id),
                Weight::Aside,
                waiting.why,
                Style::Muted,
            );
        }

        facts
    }

    /// A fault is independent of the question being reviewed.
    pub(crate) fn fault(&self, width: usize) -> Option<Fact> {
        let fault = self.mirror.fault.as_ref()?;
        let mut next = 0;
        let lines = format::text(&format!("fault · {fault}"), Style::Fault, width, &mut next);

        Some(Fact::new(Weight::Wrong, Above::Fault, lines))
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

    /// The phase in the composer border: the word alone, since the shine is
    /// the transcript's and the border spends no cell on an animation.
    /// Approval already has its own controls.
    pub fn phase(&self, now_ms: u64) -> Option<String> {
        let status = self.mirror.status.as_ref()?;
        if status.phase == Phase::Approval || self.mirror.question.is_some() {
            return None;
        }
        let delta = now_ms.saturating_sub(self.at_ms);
        if let Some((attempt, left)) = retry_time(status, delta) {
            return Some(format!("retry {attempt} in {}s", left.div_ceil(1000)));
        }

        Some(phase_label(status.phase).into())
    }

    /// When the retry countdown the border wears next changes a word. Nothing
    /// else of the border is on a clock: the mark of work still going is the
    /// transcript's, and moves on the frames its own row says.
    pub fn retry_due(&self, now_ms: u64) -> Option<u64> {
        let status = self.mirror.status.as_ref()?;
        if self.mirror.question.is_some() {
            return None;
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

/// Whether `phase` represents active ongoing work (animates the shine).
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
