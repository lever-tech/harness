//! What one exchange tells a page: the lines to send, and the state it
//! paints, within one answer's bound.
//!
//! Heavy sections (`sessions`, `known`, `blocks`, `profiles`) are emitted only when dirty and omitted when
//! unchanged, so streaming deltas never re-encode the roster or unchanged
//! history. The blocks are what give way when an answer is too large, oldest
//! first, so that what is happening now is what a page is told.

use super::{Asking, Connection, Coordinator};
use crate::{
    abi::ANSWER_MOST,
    blocks::{name, project},
    state::{Answer, BlockOut, PendingOut, PhaseOut, QuestionOut, RetryOut, Row, State},
};
use lh_core::status::Phase;
use lh_front::line::{token_window, tokens};
use lh_session::{
    record::Seq,
    roster::{self, Attention, Brief},
};
use lh_view::{
    page::{
        Key, Zoom,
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

    fn cached_end(&self) -> Option<(Seq, String)> {
        if !self.ready() {
            return None;
        }
        let hot = self.current()?;
        Some((hot.visible_end?, hot.visible_end_id.clone()?))
    }

    fn watch_end(&mut self, end: Option<(Seq, String)>) {
        if let Some(hot) = self.current_mut() {
            let seq = end.as_ref().map(|(seq, _)| *seq);
            let id = end.map(|(_, id)| id);
            if seq != hot.visible_end {
                hot.tracked.forget_dwell();
                hot.visible_end = seq;
            }
            hot.visible_end_id = id;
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

    /// What the session shown runs on, has spent and holds, as the
    /// terminal's border says it.
    fn meta(&self) -> Option<String> {
        let hot = self.current().filter(|hot| hot.tracked.has_head())?;
        let mirror = hot.tracked.mirror();
        let glance = &mirror.glance;
        let runtime = &mirror.runtime;
        let context = runtime
            .context_used
            .map(|used| match runtime.context_tokens {
                Some(window) => format!("{}/{}", tokens(used), token_window(window)),
                None => tokens(used),
            });

        let parts = [
            Some(glance.profile.clone()).filter(|profile| !profile.is_empty()),
            Some(glance.model.clone()).filter(|model| !model.is_empty()),
            glance.effort.map(|effort| effort.label().to_owned()),
            glance.usage.cost(),
            context,
            self.wall_ms
                .and_then(|now| lh_view::cache_warmth(mirror, now)),
            (self.zoom != Zoom::Steps).then(|| self.zoom.name().to_owned()),
            runtime
                .pending_settings
                .then(|| "settings pending".to_owned()),
        ];

        Some(parts.into_iter().flatten().collect::<Vec<_>>().join(" · "))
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
        blocks: Option<Vec<BlockOut>>,
        question: Option<QuestionOut>,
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
            sessions: self.roster_dirty.then(|| self.rows()),
            known: self
                .roster_dirty
                .then(|| self.briefs.keys().cloned().collect()),
            profiles: self.profiles_dirty.then(|| self.profiles.clone()),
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
            meta: self.meta(),
            phase,
            retry,
            fault,
            withdrawn: self.withdrawn.clone(),
            ask: self.ask.clone(),
            insert: self.insert.clone(),
            stop_token: self.stop_token(),
            continue_token: self.continue_token(),
            question,
            older: self.older(),
            earlier_ready: self.older() && !reading && !cut && self.earlier_fits(),
            partial: cut || trimmed || !self.earlier_fits() || (capped && !whole),
            seen_seq: seen.map(|seq| seq.to_string()),
            seen_block: end.map(|(_, id)| id),
            seen_due: (seen == visible_end).then_some(dwell_due).flatten(),
        }
    }

    /// What this answer carried once is not carried again.
    fn clear_dirty(&mut self) {
        self.roster_dirty = false;
        self.blocks_dirty = false;
        self.profiles_dirty = false;
        self.withdrawn = None;
        self.ask = None;
        self.insert = None;
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told. Unchanged heavy sections are omitted.
    pub(super) fn encode(&mut self, recorded: Vec<(String, String)>) -> Vec<u8> {
        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let notify = self.notify.take();
        let reconnect = self.reconnect();
        let question = self.asking().map(|asking| asking.out);
        let answer = |state| Answer {
            up: up.clone(),
            state,
            recorded: &recorded,
            submitted,
            refused: refused.clone(),
            reconnect,
            notify: notify.clone(),
        };

        if !self.blocks_dirty {
            let cut = self.current().is_some_and(|hot| hot.projection_cut);
            let end = self.cached_end();
            let mut answer = answer(self.state(None, question, cut, end));
            let Ok(mut bytes) = serde_json::to_vec(&answer) else {
                return b"{}".to_vec();
            };
            if bytes.len() > ANSWER_MOST {
                shed(&mut answer.state);
                bytes = serde_json::to_vec(&answer).unwrap_or_default();
            }
            self.clear_dirty();
            return bytes;
        }

        let asked = match &question {
            Some(question) => serde_json::to_vec(question).map_or(0, |bytes| bytes.len()),
            None => 2,
        };
        let bare = answer(self.state(Some(Vec::new()), None, false, None));
        let base = serde_json::to_vec(&bare).map_or(ANSWER_MOST, |bytes| bytes.len());

        let mut budget = ANSWER_MOST
            .saturating_sub(base)
            .saturating_sub(asked)
            .saturating_sub(128);

        loop {
            let (blocks, cut) = project(
                self.current_mirror(),
                self.zoom,
                budget,
                self.utc_offset_seconds,
            );
            let end = self.shown_end(&blocks);
            let state = self.state(Some(blocks), question.clone(), cut, end.clone());
            let mut answer = answer(state);
            let Ok(bytes) = serde_json::to_vec(&answer) else {
                return b"{}".to_vec();
            };
            let fits = bytes.len() <= ANSWER_MOST;

            if fits || budget == 0 {
                if let Some(hot) = self.current_mut() {
                    hot.projection_cut = cut || !fits;
                }
                self.watch_end(if fits { end } else { None });
                self.clear_dirty();
            }
            if fits {
                return bytes;
            }
            if budget == 0 {
                // Keep the exchange itself (including a prompt or refusal),
                // not a cut approval or a partial roster passed off as whole.
                let state = &mut answer.state;
                shed(state);
                state.blocks = Some(Vec::new());
                state.earlier_ready = false;
                state.partial = true;
                state.seen_seq = None;
                state.seen_block = None;
                state.seen_due = None;

                return serde_json::to_vec(&answer).unwrap_or_default();
            }
            budget /= 2;
        }
    }
}

/// What gives way when an answer is too large even without blocks: the
/// heavy sections, said empty rather than passed off as whole.
fn shed(state: &mut State) {
    state.question = None;
    state.ask = None;
    if let Some(sessions) = state.sessions.as_mut() {
        sessions.clear();
    }
    for list in [&mut state.known, &mut state.profiles]
        .into_iter()
        .flatten()
    {
        list.clear();
    }
    state.notice = Some("session details exceed this page's size limit".into());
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
