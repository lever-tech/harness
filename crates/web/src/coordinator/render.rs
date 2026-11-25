//! What one exchange tells a page: the lines to send, and the state it
//! paints, within one answer's bound.
//!
//! Heavy sections (`sessions`, `known`, `blocks`, `profiles`) are emitted
//! only when dirty and omitted when unchanged, so streaming deltas never
//! re-encode the roster or unchanged history. The blocks are what give way
//! when an answer is too large, oldest first, so that what is happening now
//! is what a page is told.

use super::{Asking, Connection, Coordinator};
use crate::{
    abi::ANSWER_MOST,
    blocks::{name, project},
    state::{Answer, BlockOut, PendingOut, PhaseOut, QuestionOut, RetryOut, Row, State},
};
use lh_core::{conversation::Call, status::Phase, value::Load};
use lh_session::{
    approvals::relative_child,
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
                hot.mirror.forget_dwell();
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

        if self.connection != Connection::Online || hot.mirror.head().is_none() {
            return None;
        }
        let status = hot.mirror.status.as_ref()?;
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
        let mirror = &hot.mirror;

        if self.connection != Connection::Online
            || hot.mirror.head().is_none()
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

    /// The call the person is asked about — from the selected session or any
    /// descendant beneath it, in stable arrival order — recorded whole with
    /// everything it would be given, or nothing at all.
    pub(super) fn asking(&self) -> Option<Asking> {
        if self.connection != Connection::Online {
            return None;
        }
        let selected = self.selected.as_deref()?;
        let hot = self.current();
        let own_head = hot.and_then(|hot| hot.mirror.head());
        let own_unanswered = hot.and_then(|hot| hot.mirror.unanswered());
        let mut own_included = false;
        struct PendingAsk<'a> {
            session: &'a str,
            call: &'a Call,
            why: &'a str,
            loads: &'a [Load],
            from: Option<&'a str>,
        }

        let mut items: Vec<PendingAsk<'_>> = Vec::new();

        for entry in self.approvals.subtree(selected) {
            if entry.session == selected {
                let matches_own = match (hot, own_head) {
                    (Some(hot), Some(_)) => match &hot.mirror.question {
                        Some(question) => {
                            question.call == entry.asked.call.id
                                && own_unanswered == Some(question.call.as_str())
                        }
                        None => hot
                            .mirror
                            .status
                            .as_ref()
                            .is_some_and(|status| status.phase == Phase::Approval),
                    },
                    _ => true,
                };
                if !matches_own {
                    continue;
                }
                own_included = true;
                items.push(PendingAsk {
                    session: &entry.session,
                    call: &entry.asked.call,
                    why: &entry.asked.why,
                    loads: &entry.asked.loads,
                    from: None,
                });
            } else {
                items.push(PendingAsk {
                    session: &entry.session,
                    call: &entry.asked.call,
                    why: &entry.asked.why,
                    loads: &entry.asked.loads,
                    from: relative_child(selected, &entry.session),
                });
            }
        }

        if !own_included
            && let Some(hot) = hot
            && own_head.is_some()
            && let Some(question) = &hot.mirror.question
            && own_unanswered == Some(question.call.as_str())
            && !self.approvals.is_answered(selected, &question.call)
            && let Some(called) = hot.mirror.history().waiting(&question.call)
        {
            items.push(PendingAsk {
                session: selected,
                call: called.call(),
                why: &question.why,
                loads: &question.loads,
                from: None,
            });
        }

        let total = items.len();
        let head_item = items.into_iter().next()?;
        let loads = head_item
            .loads
            .iter()
            .map(format_load)
            .collect::<Vec<_>>()
            .join("\n");
        let head = own_head.unwrap_or(0);
        let token = token(&[
            "ask",
            &self.generation.to_string(),
            &head.to_string(),
            selected,
            head_item.session,
            &head_item.call.id,
            head_item.why,
            &loads,
            &head_item.call.function.arguments,
        ]);

        Some(Asking {
            session: head_item.session.to_owned(),
            wire: head_item.call.id.clone(),
            out: QuestionOut {
                token,
                session: head_item.session.to_owned(),
                from: head_item.from.map(str::to_owned),
                queued: (total > 1).then_some(total),
                tool: head_item.call.function.name.clone(),
                arguments: head_item.call.function.arguments.clone(),
                why: head_item.why.to_owned(),
                loads,
            },
        })
    }

    /// What the session shown runs on, has spent and holds, as the
    /// terminal's border says it.
    fn meta(&self) -> Option<String> {
        let hot = self.current().filter(|hot| hot.mirror.head().is_some())?;
        let mirror = &hot.mirror;
        let glance = &mirror.glance;
        let runtime = &mirror.runtime;

        let pending = &runtime.pending;
        let pending_settings = lh_view::has_unshown_pending_settings(mirror, true, true);

        let parts = [
            lh_view::profile_status(mirror),
            Some(glance.model.clone()).filter(|model| !model.is_empty()),
            lh_view::effort_status(mirror),
            glance.usage.cost(),
            lh_view::context(mirror),
            self.wall_ms
                .and_then(|now| lh_view::cache_warmth(mirror, now)),
            (self.zoom != Zoom::Steps).then(|| self.zoom.name().to_owned()),
            pending_settings.then(|| "settings pending".to_owned()),
            pending.compact.then(|| "compacting next".to_owned()),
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
        let answered = hot.and_then(|hot| hot.mirror.answered());
        let approval_waiting = self.phase() == Some(Phase::Approval) && answered.is_none();

        let phase = if approval_waiting && question.is_none() {
            Some(PhaseOut {
                label: "Approval details unavailable".into(),
                active: false,
            })
        } else if question.as_ref().is_some_and(|q| q.from.is_none()) {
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

        let reading = hot.is_some_and(|hot| hot.mirror.reading());
        let trimmed = hot.is_some_and(|hot| hot.mirror.trimmed());
        let capped = hot.is_some_and(|hot| hot.mirror.capped());
        let visible_end = hot.and_then(|hot| hot.visible_end);
        let dwell_due = hot.and_then(|hot| hot.mirror.seen_due());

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

    /// What this answer carried is not carried again unchanged.
    fn clear_dirty(&mut self) {
        self.roster_dirty = false;
        self.blocks_dirty = false;
        self.profiles_dirty = false;
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told. Unchanged heavy sections are omitted.
    pub(super) fn encode(&mut self, recorded: Vec<(String, String)>) -> Vec<u8> {
        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let notify = self.notify.take();
        let withdrawn = self.withdrawn.take();
        let ask = self.ask.take();
        let insert = self.insert.take();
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
            withdrawn: withdrawn.as_ref(),
            ask: ask.as_ref(),
            insert: insert.as_deref(),
        };

        if !self.blocks_dirty {
            let cut = self.current().is_some_and(|hot| hot.projection_cut);
            let end = self.cached_end();
            let mut answer = answer(self.state(None, question, cut, end));
            let Ok(mut bytes) = serde_json::to_vec(&answer) else {
                return b"{}".to_vec();
            };
            if bytes.len() > ANSWER_MOST {
                shed(&mut answer);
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
                shed(&mut answer);
                let state = &mut answer.state;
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
fn shed(answer: &mut Answer) {
    let asked = answer.ask.take().map(|ask| ask.name);
    let state = &mut answer.state;
    state.question = None;
    if let Some(sessions) = state.sessions.as_mut() {
        sessions.clear();
    }
    for list in [&mut state.known, &mut state.profiles]
        .into_iter()
        .flatten()
    {
        list.clear();
    }
    state.notice = Some(match asked {
        Some(name) => format!("{name}: the choices exceed this page's size limit"),
        None => "session details exceed this page's size limit".into(),
    });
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
