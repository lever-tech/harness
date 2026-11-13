//! The always-visible status surface, separate from scrollable history.
use super::format;
use lh_core::status::{Phase, Status};
use lh_front::{Line, line::Style};
use lh_session::protocol::{Mirror, Question};

/// An owner's live facts anchored to the client's monotonic observation time.
/// Replace this snapshot on owner updates, not on each timer repaint.
pub struct Live {
    status: Option<Status>,
    question: Option<Question>,
    fault: Option<String>,
    at_ms: u64,
}

impl Live {
    /// Capture live facts and when the client observed this status, without history layout.
    pub fn new(mirror: &Mirror, at_ms: u64) -> Self {
        Self {
            status: mirror.status.clone(),
            question: mirror.question.clone(),
            fault: mirror.fault.clone(),
            at_ms,
        }
    }

    /// Render uncollapsed faults, consent and status using a supplied monotonic time.
    pub fn lines(&self, now_ms: u64, width: usize) -> Vec<Line> {
        let mut lines = Vec::new();
        if let Some(fault) = &self.fault {
            lines.extend(format::text(
                &format!("fault · {fault}"),
                Style::Accent,
                width,
            ));
        }
        if let Some(question) = &self.question {
            let label = self
                .status
                .as_ref()
                .and_then(|status| status.call.as_deref());
            let label = label.unwrap_or(&question.call);
            let head = format!("approval required · {label}");
            lines.extend(format::text(&head, Style::Accent, width));
            lines.extend(format::text(&question.why, Style::Secondary, width));
        }
        if let Some(status) = &self.status {
            let delta = now_ms.saturating_sub(self.at_ms);
            lines.extend(status_lines(status, delta, width));
            if self.question.is_none()
                && let Some(call) = &status.call
            {
                lines.extend(format::text(call, Style::Secondary, width));
            }
        }

        lines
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
        facts.push(format!(
            "retry in {remaining}s ({}/{})",
            retry.attempt, retry.of
        ));
    }
    facts.push(format!(
        "turn {}",
        format::duration(turn_ms / 1000 * 1000, false)
    ));

    format::text(&facts.join(" · "), Style::Secondary, width)
}
