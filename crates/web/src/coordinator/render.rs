//! What one exchange tells a page: the lines to send, and the state it
//! paints, within one answer's bound.
//!
//! The blocks are what give way when an answer is too large, oldest first,
//! so that what is happening now is what a page is told.

use super::{Asking, Connection, Coordinator};
use crate::{
    abi::ANSWER_MOST,
    blocks::{name, project},
    state::{Answer, BlockOut, PendingOut, PhaseOut, QuestionOut, RetryOut, Row, State, Withdrawn},
};
use lh_core::status::Phase;
use lh_session::{
    record::Seq,
    roster::{self, Attention, Brief},
};
use lh_view::{
    page::{
        Key,
        lines::live::{format_load, phase_active, phase_label},
    },
    roster::{label, news},
};

impl Coordinator {
    fn phase(&self) -> Option<Phase> {
        self.current_mirror()
            .status
            .as_ref()
            .map(|status| status.phase)
    }

    fn shown_end(&self, blocks: &[BlockOut]) -> Option<(Seq, String)> {
        let (seq, turn) = self.current_mirror().history().last_done()?;
        let id = name(&Key::Footer(turn));

        (self.ready() && blocks.iter().any(|block| block.id == id)).then_some((seq, id))
    }

    fn watch_end(&mut self, end: Option<Seq>) {
        if let Some(hot) = self.current_mut()
            && end != hot.visible_end
        {
            hot.tracked.forget_dwell();
            hot.visible_end = end;
        }
    }

    /// What a stop must carry to be about the turn running now, on this
    /// connection.
    pub(super) fn stop_token(&self) -> Option<String> {
        let session = self.selected.as_ref()?;
        let hot = self.current()?;

        if self.connection != Connection::Online || !hot.tracked.has_head() {
            return None;
        }
        let status = hot.tracked.mirror().status.as_ref()?;
        if status.phase == Phase::Stopping {
            return None;
        }

        Some(token(&[
            "stop",
            &self.generation.to_string(),
            session,
            &status.run.to_string(),
        ]))
    }

    /// What a Continue must carry to be about the session as it stands now,
    /// on this connection: nothing runs, no prompt of this page's is in
    /// flight, and the owner's runtime reports `can_continue`.
    pub(super) fn continue_token(&self) -> Option<String> {
        let session = self.selected.as_ref()?;
        let hot = self.current()?;
        let mirror = hot.tracked.mirror();

        if self.connection != Connection::Online
            || !hot.tracked.has_head()
            || mirror.status.is_some()
            || self.pending().is_some()
            || !mirror.runtime.can_continue
        {
            return None;
        }

        Some(token(&[
            "continue",
            &self.generation.to_string(),
            session,
            &mirror.history().next().to_string(),
        ]))
    }

    /// The call the person is asked about: the one recorded whole, with
    /// everything it would be given, or nothing at all — a cut preview is
    /// nothing to consent to.
    pub(super) fn asking(&self) -> Option<Asking> {
        let session = self.selected.as_ref()?;
        let hot = self.current()?;

        if self.connection != Connection::Online || !hot.tracked.has_head() {
            return None;
        }
        let call_id = hot.tracked.question()?;
        let mirror = hot.tracked.mirror();
        let question = mirror.question.as_ref()?;
        let called = mirror.history().waiting(call_id)?;
        let call = called.call();
        let loads = question
            .loads
            .iter()
            .map(format_load)
            .collect::<Vec<_>>()
            .join("\n");
        let token = token(&[
            "ask",
            &self.generation.to_string(),
            &hot.tracked.head_next().to_string(),
            session,
            &question.call,
            &question.why,
            &loads,
            &call.function.arguments,
        ]);

        Some(Asking {
            wire: question.call.clone(),
            out: QuestionOut {
                token,
                tool: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
                why: question.why.clone(),
                loads,
            },
        })
    }

    /// The list, as every client of the owner's orders and words it.
    fn rows(&self) -> Vec<Row> {
        roster::list(self.briefs.values(), self.selected.as_deref())
            .into_iter()
            .map(|(depth, brief)| Row {
                id: brief.id.clone(),
                name: label(&self.briefs, &brief.id),
                depth,
                attention: attention(brief),
                summary: news(brief),
            })
            .collect()
    }

    fn state(
        &self,
        blocks: Vec<BlockOut>,
        question: Option<QuestionOut>,
        withdrawn: Option<Withdrawn>,
        cut: bool,
        end: Option<(Seq, String)>,
    ) -> State {
        let seen = end.as_ref().map(|(seq, _)| *seq);
        let hot = self.current();
        let mirror = self.current_mirror();
        let whole = mirror.history().whole();
        let status = mirror.status.as_ref();
        let answered = hot.and_then(|hot| hot.tracked.answered());
        let approval_waiting = self.phase() == Some(Phase::Approval) && answered.is_none();

        let phase = if approval_waiting && question.is_none() {
            Some(PhaseOut {
                label: "Approval details unavailable".into(),
                active: false,
            })
        } else if question.is_some() {
            None
        } else {
            status.and_then(|status| {
                (status.phase != Phase::Approval).then(|| PhaseOut {
                    label: phase_label(status.phase).into(),
                    active: phase_active(status.phase),
                })
            })
        };

        let retry = status
            .and_then(|status| status.retry.as_ref())
            .map(|retry| RetryOut {
                attempt: retry.attempt,
                in_ms: retry.in_ms,
            });
        let fault = mirror.fault.as_ref().map(|fault| fault.summary.clone());

        let reading = hot.is_some_and(|hot| hot.tracked.reading().is_some());
        let trimmed = hot.is_some_and(|hot| hot.tracked.trimmed());
        let capped = hot.is_some_and(|hot| hot.tracked.capped());
        let visible_end = hot.and_then(|hot| hot.visible_end);
        let dwell_due = hot.and_then(|hot| hot.tracked.seen_due());

        State {
            connection: self.connection.name(),
            selected: self.selected.clone(),
            sessions: self.rows(),
            known: self.briefs.keys().cloned().collect(),
            profiles: self.profiles.clone(),
            creating: self.creating.is_some(),
            ready: self.ready(),
            notice: self.notice.clone(),
            pending: self.pending().map(|(session, pending)| PendingOut {
                session: session.to_owned(),
                text: if pending.uncertain {
                    pending.text.clone()
                } else {
                    String::new()
                },
                uncertain: pending.uncertain,
            }),
            recovered: self.recovered.clone(),
            blocks,
            phase,
            retry,
            fault,
            withdrawn,
            stop_token: self.stop_token(),
            continue_token: self.continue_token(),
            question,
            approval_waiting,
            older: self.older(),
            earlier_ready: self.older() && !reading && !cut && self.earlier_fits(),
            partial: cut || trimmed || !self.earlier_fits() || (capped && !whole),
            seen_seq: seen.map(|seq| seq.to_string()),
            seen_block: end.map(|(_, id)| id),
            seen_due: (seen == visible_end).then_some(dwell_due).flatten(),
        }
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told.
    pub(super) fn encode(&mut self, recorded: Vec<(String, String)>) -> Vec<u8> {
        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let withdrawn = self.withdrawn.take();
        let question = self.asking().map(|asking| asking.out);
        let asked = match &question {
            Some(question) => serde_json::to_vec(question).map_or(0, |bytes| bytes.len()),
            None => 2,
        };
        let bare = self.state(Vec::new(), None, withdrawn.clone(), false, None);
        let base = serde_json::to_vec(&Answer {
            up: Vec::new(),
            state: bare,
            recorded: &recorded,
            submitted,
            refused: None,
            reconnect: false,
        })
        .map_or(ANSWER_MOST, |bytes| bytes.len());

        let mut budget = ANSWER_MOST
            .saturating_sub(base)
            .saturating_sub(asked)
            .saturating_sub(128);

        loop {
            let (blocks, cut) = project(self.current_mirror(), budget, self.utc_offset_seconds);
            let end = self.shown_end(&blocks);
            let seq = end.as_ref().map(|(seq, _)| *seq);
            let state = self.state(blocks, question.clone(), withdrawn.clone(), cut, end);
            let mut answer = Answer {
                up: up.clone(),
                state,
                recorded: &recorded,
                submitted,
                refused: refused.clone(),
                reconnect: self.reconnect(),
            };
            let Ok(bytes) = serde_json::to_vec(&answer) else {
                return b"{}".to_vec();
            };

            if bytes.len() <= ANSWER_MOST {
                if let Some(hot) = self.current_mut() {
                    hot.projection_cut = cut;
                }
                self.watch_end(seq);
                return bytes;
            }
            if budget == 0 {
                // Keep the exchange itself (including a prompt or refusal),
                // not a cut approval or a partial roster passed off as whole.
                answer.state.blocks.clear();
                answer.state.question = None;
                answer.state.sessions.clear();
                answer.state.profiles.clear();
                if let Some(hot) = self.current_mut() {
                    hot.projection_cut = true;
                }
                answer.state.earlier_ready = false;
                answer.state.partial = true;
                self.watch_end(None);
                answer.state.seen_seq = None;
                answer.state.seen_block = None;
                answer.state.seen_due = None;
                answer.state.notice = Some("session details exceed this page's size limit".into());

                return serde_json::to_vec(&answer).unwrap_or_default();
            }
            budget /= 2;
        }
    }
}

/// What a session's end is to a person, in a word.
fn attention(brief: &Brief) -> &'static str {
    match brief.attention() {
        Attention::Asking => "asking",
        Attention::Failed => "failed",
        Attention::Unseen => "unseen",
        Attention::Running => "running",
        Attention::Idle => "idle",
    }
}

/// A name for a control, from everything that makes it the one showing now.
///
/// It is no secret and no signature: it is how a page's click on a control
/// it drew earlier, on another connection or another call, is not taken for
/// consent to this one.
fn token(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;

    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash ^= 0x1f;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }

    format!("{hash:016x}")
}
