//! What one exchange tells a page: the lines to send, and the state it
//! paints, within one answer's bound.
//!
//! The blocks are what give way when an answer is too large, oldest first,
//! so that what is happening now is what a page is told.

use super::{Asking, Connection, Coordinator};
use crate::{
    abi::ANSWER_MOST,
    blocks::{name, project},
    state::{Answer, BlockOut, PendingOut, QuestionOut, Row, State},
};
use lh_core::{
    status::Phase,
    value::{Kind as ValueKind, Load},
};
use lh_session::{
    history::{End, Kind},
    record::{Outcome, Seq},
    roster::{self, Attention, Brief},
};
use lh_view::{
    page::Key,
    roster::{label, news},
};

impl Coordinator {
    fn phase(&self) -> Option<Phase> {
        self.mirror.status.as_ref().map(|status| status.phase)
    }

    fn shown_end(&self, blocks: &[BlockOut]) -> Option<(Seq, String)> {
        let (seq, turn) = self.mirror.history().last_done()?;
        let id = name(&Key::Footer(turn));

        (self.ready() && blocks.iter().any(|block| block.id == id)).then_some((seq, id))
    }

    fn watch_end(&mut self, end: Option<Seq>) {
        if end != self.visible_end {
            self.dwell.forget();
            self.visible_end = end;
        }
    }

    /// What a stop must carry to be about the turn running now, on this
    /// connection.
    pub(super) fn stop_token(&self) -> Option<String> {
        let session = self.selected.as_ref()?;

        if self.connection != Connection::Online || !self.head {
            return None;
        }
        let status = self.mirror.status.as_ref()?;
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

    /// What a Continue must carry to be about the turn the log ended last,
    /// on this connection: nothing runs, no prompt of this page's is in
    /// flight, and that turn failed or was stopped.
    pub(super) fn continue_token(&self) -> Option<String> {
        let session = self.selected.as_ref()?;

        if self.connection != Connection::Online
            || !self.head
            || self.mirror.status.is_some()
            || self.pending.is_some()
        {
            return None;
        }
        let (seq, id) = self.mirror.history().last_done()?;
        let node = self
            .mirror
            .history()
            .nodes()
            .iter()
            .find(|node| node.id == id)?;
        let Kind::Turn(turn) = &node.kind else {
            return None;
        };
        let End::Done(done) = &turn.end else {
            return None;
        };
        if !matches!(done.outcome, Outcome::Failed | Outcome::Cancelled) {
            return None;
        }

        Some(token(&[
            "continue",
            &self.generation.to_string(),
            session,
            &seq.to_string(),
        ]))
    }

    /// The call the person is asked about: the one recorded whole, with
    /// everything it would be given, or nothing at all — a cut preview is
    /// nothing to consent to.
    pub(super) fn asking(&self) -> Option<Asking> {
        let session = self.selected.as_ref()?;

        if self.connection != Connection::Online || !self.head {
            return None;
        }
        let question = self.mirror.question.as_ref()?;
        if self.answered.as_deref() == Some(question.call.as_str()) {
            return None;
        }
        let called = self.mirror.history().waiting(&question.call)?;
        let call = called.call();
        let loads = loads_text(&question.loads);
        let token = token(&[
            "ask",
            &self.generation.to_string(),
            &self.head_next.to_string(),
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
        cut: bool,
        end: Option<(Seq, String)>,
    ) -> State {
        let seen = end.as_ref().map(|(seq, _)| *seq);
        let whole = self.mirror.history().whole();

        State {
            connection: self.connection.name(),
            selected: self.selected.clone(),
            sessions: self.rows(),
            known: self.briefs.keys().cloned().collect(),
            profiles: self.profiles.clone(),
            creating: self.creating.is_some(),
            ready: self.ready(),
            notice: self.notice.clone(),
            pending: self.pending.as_ref().map(|pending| PendingOut {
                session: pending.session.clone(),
                text: if pending.uncertain {
                    pending.text.clone()
                } else {
                    String::new()
                },
                uncertain: pending.uncertain,
            }),
            recovered: self.recovered.clone(),
            blocks,
            phase: self.phase().map(|phase| phase.label().to_owned()),
            stop_token: self.stop_token(),
            continue_token: self.continue_token(),
            question,
            approval_waiting: self.phase() == Some(Phase::Approval) && self.answered.is_none(),
            older: self.older(),
            earlier_ready: self.older() && self.reading.is_none() && !cut && self.earlier_fits(),
            partial: cut || self.trimmed || !self.earlier_fits() || (self.capped && !whole),
            seen_seq: seen.map(|seq| seq.to_string()),
            seen_block: end.map(|(_, id)| id),
            seen_due: (seen == self.visible_end)
                .then(|| self.dwell.due())
                .flatten(),
        }
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told.
    pub(super) fn encode(&mut self, recorded: Vec<(String, String)>) -> Vec<u8> {
        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let question = self.asking().map(|asking| asking.out);
        let asked = match &question {
            Some(question) => serde_json::to_vec(question).map_or(0, |bytes| bytes.len()),
            None => 2,
        };
        let bare = self.state(Vec::new(), None, false, None);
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
            let (blocks, cut) = project(&self.mirror, budget, self.utc_offset_seconds);
            let end = self.shown_end(&blocks);
            let seq = end.as_ref().map(|(seq, _)| *seq);
            let state = self.state(blocks, question.clone(), cut, end);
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
                self.projection_cut = cut;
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
                self.projection_cut = true;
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

/// Every input a call would be given, frozen: what it is, and how much.
fn loads_text(loads: &[Load]) -> String {
    let lines: Vec<String> = loads
        .iter()
        .map(|load| {
            let value = &load.value;
            let kind = match value.kind {
                ValueKind::Bytes => "bytes",
                ValueKind::Json => "json",
            };
            let mut says = format!("{} ← {} · {} {}", load.slot, load.name, value.bytes, kind);

            if let Some(media) = &value.media {
                says.push_str(" · ");
                says.push_str(media);
            }
            if let Some(lines) = value.lines {
                says.push_str(&format!(" · {lines} lines"));
            }
            if value.partial {
                says.push_str(" · partial");
            }
            says
        })
        .collect();

    lines.join("\n")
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
