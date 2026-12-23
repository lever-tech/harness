//! What one exchange tells a page: the lines to send, and the state it
//! paints, within one answer's bound.
//!
//! Heavy sections (`sessions`, `known`, `blocks`, `profiles`) are emitted
//! only when dirty and omitted when unchanged, so streaming deltas never
//! re-encode the roster or unchanged history. The blocks are what give way
//! when an answer is too large, oldest first, so that what is happening now
//! is what a page is told.

use super::{Asking, Connection, Coordinator, Exchange, notice::trimmed};
use crate::{
    abi::ANSWER_MOST,
    blocks::{BLOCKS_MOST, name, project},
    state::{
        Answer, AttachmentOut, BlockOut, FileOut, LimitsOut, PendingOut, PhaseOut, QuestionOut,
        RetryOut, RingOut, Row, SettingOut, SettingsOut, ShellOut, State,
    },
};
use lh_client::{
    approvals::relative_child,
    mirror::Mirror,
    protocol::UploadedKind,
    record::Seq,
    roster::{self, Attention, Brief},
};
use lh_core::{conversation::Call, model::Effort, status::Phase, value::Load};
use lh_view::{
    page::{
        Key, Zoom,
        lines::live::{format_load, phase_active, phase_label},
    },
    roster::{detail, label, news},
};

/// One approval waiting beneath the session on screen, with where it stands
/// and with what its answer must carry.
pub(super) struct PendingAsk<'a> {
    pub(super) session: &'a str,
    pub(super) call: &'a Call,
    why: &'a str,
    loads: &'a [Load],
    from: Option<&'a str>,
}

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

    /// Whether nothing typed would go on with the session as it stands now,
    /// on this connection: nothing of this page's is in flight, and the
    /// owner's runtime reports `can_continue`.
    ///
    /// That report is the owner's own verdict, and it says what the two
    /// checks the terminal keeps elsewhere would say: it is the machine's
    /// idle and resumable at once, and a window that has said nothing of
    /// itself has no runtime to report it. A page that lagged the owner by a
    /// round trip sends a go-on the owner refuses, as the terminal does.
    pub(super) fn can_continue(&self) -> bool {
        self.connection == Connection::Online
            && self.pending().is_none()
            && self.current_mirror().runtime.can_continue
    }

    /// The prompts of the transcript whose going back changes something: the
    /// rows that draw the way back to the point before them, on the one rule
    /// the palette's own rows keep. A turn at work or a window that has said
    /// nothing draws none: a control that is no way back is no control.
    fn rewindable(&self) -> Vec<String> {
        if !self.ready() || self.current_mirror().status.is_some() {
            return Vec::new();
        }
        let timeline = self.current_mirror().history().timeline();
        let ids = (timeline.points().iter().enumerate())
            .filter(|(at, point)| {
                point.prompt().is_some() && lh_view::ask::point_at(timeline, point.to) == Ok(*at)
            })
            .filter_map(|(_, point)| Some(format!("{}:user", point.to.checked_add(1)?)));
        // A page draws the newest blocks and no older one: a prompt past them
        // is no row this list is read for, and the state says no more than
        // the blocks it is sent beside can use.
        let ids: Vec<String> = ids.collect();
        let past = ids.len().saturating_sub(BLOCKS_MOST);

        (ids.into_iter()).skip(past).collect()
    }

    /// Every approval waiting beneath the session on screen, in the order
    /// every client of the owner's shows them: the subtree's in arrival
    /// order, each as the owner last said it, and the shown session's own
    /// when it asks and the others do not already carry it.
    pub(super) fn approval_queue(&self) -> Vec<PendingAsk<'_>> {
        let Some(selected) = self.selected.as_deref() else {
            return Vec::new();
        };
        let hot = self.current();
        let own_head = hot.and_then(|hot| hot.mirror.head());
        let own_unanswered = hot.and_then(|hot| hot.mirror.unanswered());
        let mut own_included = false;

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

        items
    }

    /// Where in `items` the person stepped to, or the head of the queue.
    pub(super) fn review_index(&self, items: &[PendingAsk<'_>]) -> usize {
        let focus = self.review_focus.as_ref();
        let found = focus.and_then(|(session, call)| {
            items
                .iter()
                .position(|item| item.session == session.as_str() && &item.call.id == call)
        });

        found.unwrap_or(0)
    }

    /// The approval the person stepped to is no longer waiting: the queue
    /// begins again at its head.
    pub(super) fn reconcile_review(&mut self) {
        let Some((session, call)) = self.review_focus.as_ref() else {
            return;
        };
        let waiting = self
            .approval_queue()
            .iter()
            .any(|item| item.session == session.as_str() && &item.call.id == call);

        if !waiting {
            self.review_focus = None;
        }
    }

    /// The call the person is asked about — from the selected session or any
    /// descendant beneath it, at the place in the queue they stepped to —
    /// recorded whole with everything it would be given, or nothing at all.
    pub(super) fn asking(&self) -> Option<Asking> {
        if self.connection != Connection::Online {
            return None;
        }
        let selected = self.selected.as_deref()?;
        let own_head = self.current().and_then(|hot| hot.mirror.head());
        let items = self.approval_queue();
        let total = items.len();
        let idx = self.review_index(&items);
        let head_item = items.into_iter().nth(idx)?;
        let loads = head_item
            .loads
            .iter()
            .map(format_load)
            .collect::<Vec<_>>()
            .join("\n");
        let head = own_head.unwrap_or(0);
        let (call, asks) = lh_view::page::lines::calls::asked(head_item.call);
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
                index: (total > 1).then_some(idx.saturating_add(1)),
                tool: head_item.call.function.name.clone(),
                call,
                asks,
                why: head_item.why.to_owned(),
                loads,
            },
        })
    }

    /// The profile the session on screen says it runs on, where it says one.
    pub(super) fn selected_profile(&self) -> Option<String> {
        let profile = &self.current_mirror().glance.profile;

        (!profile.is_empty()).then(|| profile.clone())
    }

    /// The files a prompt may send along now: the shown profile's, once they
    /// have arrived, and nothing of another profile's.
    pub(super) fn loadables(&self) -> Vec<FileOut> {
        let wanted = self.selected_profile();
        let arrived =
            self.loadable_tag.is_none() && wanted.is_some() && wanted == self.loadable_profile;

        if !arrived {
            return Vec::new();
        }

        self.loadable
            .iter()
            .map(|file| FileOut {
                name: file.name.clone(),
                about: file.about.clone(),
            })
            .collect()
    }

    /// Whether the profile's files were read: with none listed, the profile
    /// has none rather than not having been asked yet.
    pub(super) fn loadable_known(&self) -> bool {
        let wanted = self.selected_profile();

        self.loadable_tag.is_none() && wanted.is_some() && wanted == self.loadable_profile
    }

    /// What the session the next send makes is to be, where none is shown:
    /// the profile chosen, its effort chosen else the profile's own, where
    /// each of that profile's shells was told to run, and the efforts it
    /// allows.
    fn fresh_settings(&self) -> Option<SettingsOut> {
        let offer = self.fresh_profile()?;
        let efforts = super::commands::efforts(&offer);
        let efforts = efforts.iter().map(|effort| effort.label().to_owned());

        Some(SettingsOut {
            profile: SettingOut {
                now: Some(offer.name.clone()),
                next: None,
            },
            effort: SettingOut {
                now: self
                    .fresh
                    .picks
                    .effort
                    .or(offer.effort)
                    .map(|effort| effort.label().to_owned()),
                next: None,
            },
            efforts: efforts.collect(),
            // No session has begun, so no shell has a directory of its own
            // yet: only what the person gave is true of one, and the owner
            // reads it when it makes the session.
            shells: (offer.shells.iter())
                .map(|name| ShellOut {
                    name: name.clone(),
                    // A profile not read now has said nothing of what its
                    // shells take: the command is offered.
                    moves: offer
                        .moving_shells
                        .as_ref()
                        .is_none_or(|moving| moving.contains(name)),
                    runs: SettingOut {
                        now: self.fresh.shells.get(name).cloned(),
                        next: None,
                    },
                })
                .collect(),
        })
    }

    /// What the session shown is set to, where one is shown: its profile, its
    /// effort and where each of its shells runs, as they are and as a mid-turn
    /// change staged them, and every effort it can run at.
    fn settings(&self) -> Option<SettingsOut> {
        if self.selected.is_none() {
            return self.fresh_settings();
        }
        let current = self.current()?;
        let mirror = &current.mirror;
        let glance = &mirror.glance;
        let runtime = &mirror.runtime;

        let now_profile = Some(glance.profile.clone()).filter(|now| !now.is_empty());
        let next_profile = runtime
            .pending
            .profile
            .clone()
            .filter(|next| !next.is_empty() && now_profile.as_deref() != Some(next.as_str()));

        // A staged effort is a change: one equal to what the session runs at
        // now says nothing, as the terminal's own line says nothing of it.
        let now_effort = glance.effort;
        let staged = runtime
            .pending
            .effort
            .map(|effort| effort.unwrap_or(Effort::Default));
        let next_effort = staged.filter(|next| match now_effort {
            Some(now) => *next != now,
            None => *next != Effort::Default,
        });

        let efforts = runtime.efforts.as_deref().unwrap_or(&Effort::ALL);
        let efforts = efforts
            .iter()
            .map(|effort| effort.label().to_owned())
            .collect();

        Some(SettingsOut {
            profile: SettingOut {
                now: now_profile,
                next: next_profile,
            },
            effort: SettingOut {
                now: now_effort.map(|effort| effort.label().to_owned()),
                next: next_effort.map(|effort| effort.label().to_owned()),
            },
            efforts,
            shells: shell_rows(mirror),
        })
    }

    /// The files the session shown holds for a prompt of the person's, in the
    /// order they arrived.
    fn attachments(&self) -> Vec<AttachmentOut> {
        let Some(session) = self.selected.as_deref() else {
            return Vec::new();
        };

        self.tray
            .staged(session)
            .iter()
            .map(|item| AttachmentOut {
                slot: item.slot,
                id: item.file.id.clone(),
                name: item.file.name.clone(),
                kind: match item.file.kind {
                    UploadedKind::Media => "media",
                    UploadedKind::Text => "text",
                },
                bytes: item.file.bytes,
            })
            .collect()
    }

    /// Whether a file of the session shown is still arriving: its prompt
    /// waits for it.
    fn uploading(&self) -> bool {
        self.selected
            .as_deref()
            .is_some_and(|session| self.tray.uploading(session))
    }

    /// How full the context window is, in hundredths of it, where the owner
    /// has said both how much is used and how much it holds: the one gauge
    /// a page draws as a bar, and no line of [`Coordinator::meta`]'s parse.
    fn context_percent(&self) -> Option<u8> {
        if self.selected.is_none() {
            return self.fresh_window().map(|_| 0);
        }
        let runtime = &self.current_mirror().runtime;
        let used = runtime.context_used?;
        let threshold = runtime.context_tokens.filter(|tokens| *tokens > 0)?;

        // Clamped to the window, so a hundredth of it is no more than a
        // hundred, whatever the owner counted.
        let percent = (u128::from(used.min(threshold)) * 100 / u128::from(threshold)) as u8;

        Some(percent)
    }

    /// How full the context is, as the terminal's border says it.
    fn context(&self) -> Option<String> {
        if self.selected.is_none() {
            return self.fresh_window().map(|window| lh_view::gauge(0, window));
        }
        let hot = self.current().filter(|hot| hot.mirror.head().is_some())?;

        lh_view::context(&hot.mirror)
    }

    /// The context window a session of the profile chosen would start with,
    /// where the owner has said it.
    fn fresh_window(&self) -> Option<u64> {
        let offer = self.fresh_profile()?;

        offer.context_tokens.filter(|tokens| *tokens > 0)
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
            lh_view::model_status(mirror),
            lh_view::effort_status(mirror),
            glance.usage.money_short(),
            lh_view::context(mirror),
            self.wall_ms
                .and_then(|now| lh_view::cache_warmth(mirror, now)),
            self.wall_ms
                .and_then(|now| lh_view::limits(mirror, now))
                .map(|plan| plan.text),
            (self.zoom != Zoom::default()).then(|| self.zoom.name().to_owned()),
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
                opening: brief.opening.clone().unwrap_or_default(),
                depth,
                attention: attention(brief),
                summary: news(brief),
                detail: detail(brief).unwrap_or_default().into(),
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
        // What the plan has left: a window that resets is dropped by the
        // sight this answers, not by one the owner has to make.
        let limits = hot
            .filter(|hot| hot.mirror.head().is_some())
            .zip(self.wall_ms)
            .and_then(|(hot, wall)| {
                let plan = lh_view::limits(&hot.mirror, wall)?;

                Some(LimitsOut {
                    text: plan.text,
                    level: plan.word,
                })
            });

        // When the page is to look again, on its own clock, because a word it
        // says changes then: a countdown turning its minute, the end of the
        // countdown a miss was measured at, a plan's window resetting, or a
        // need that has stood long enough to ring. The
        // sooner of them, and nothing where nothing is to change by itself.
        let due = hot
            .filter(|hot| hot.mirror.head().is_some())
            .zip(self.wall_ms)
            .zip(self.now_ms)
            .and_then(|((hot, wall), now)| {
                let cache = lh_view::cache_due_in(&hot.mirror, wall);
                let reset = lh_view::next_reset(&hot.mirror, wall);

                cache
                    .into_iter()
                    .chain(reset)
                    .min()
                    .map(|left| now.saturating_add(left))
            })
            .into_iter()
            .chain(self.alerts.due())
            .min();

        let reading = hot.is_some_and(|hot| hot.mirror.reading());
        let trimmed = hot.is_some_and(|hot| hot.mirror.trimmed());
        let capped = hot.is_some_and(|hot| hot.mirror.capped());
        let visible_end = hot.and_then(|hot| hot.visible_end);
        let dwell_due = hot.and_then(|hot| hot.mirror.seen_due());

        // A pending approval is decided first: a steer would cancel it.
        let can_steer = self.ready()
            && question.is_none()
            && self.stop_token().is_some()
            && !mirror.glance.queue.is_empty();

        State {
            connection: self.connection.name(),
            selected: self.selected.clone(),
            sessions: self.roster_dirty.then(|| self.rows()),
            known: self
                .roster_dirty
                .then(|| self.briefs.keys().cloned().collect()),
            profiles: self.profiles_dirty.then(|| {
                self.profiles
                    .iter()
                    .map(|offer| offer.name.clone())
                    .collect()
            }),
            loadable: self.loadable_dirty.then(|| self.loadables()),
            loadable_known: self.loadable_known(),
            inert: self.inert(),
            creating: self.creating.is_some(),
            ready: self.ready(),
            blank: self.blank(),
            notice: self.notice_out(),
            notices: self.notices_dirty.then(|| self.log_out()),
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
            rewindable: self.rewindable(),
            zoom: self.zoom.name(),
            settings: self.settings(),
            attachments: self.attachments(),
            uploading: self.uploading(),
            context_percent: self.context_percent(),
            context: self.context(),
            limits,
            due,
            phase,
            retry,
            fault,
            stop_token: self.stop_token(),
            can_continue: self.can_continue(),
            question,
            can_steer,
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
        self.loadable_dirty = false;
        self.notices_dirty = false;
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told. Unchanged heavy sections are omitted.
    pub(super) fn encode(&mut self, recorded: Vec<(String, String)>) -> Exchange {
        self.reconcile_review();

        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let notify = self.ring.take().map(|ring| RingOut {
            session: ring.session,
            title: ring.title,
            body: ring.body,
        });
        let returned = self.returned.take();
        let ask = self.ask.take();
        let insert = self.insert.take();
        let drafts: Vec<crate::state::DraftOut> =
            std::mem::take(&mut self.drafts).into_values().collect();
        let conflicts: Vec<crate::state::ConflictOut> =
            std::mem::take(&mut self.conflicts).into_values().collect();
        let draft_failed: Vec<String> =
            std::mem::take(&mut self.draft_failed).into_iter().collect();
        let upload_tag = self.upload_tag.take();
        let reconnect = self.reconnect();
        let question = self.asking().map(|asking| asking.out);
        let answer = |state| Answer {
            up: up.clone(),
            state,
            recorded: recorded.clone(),
            submitted,
            refused: refused.clone(),
            reconnect,
            notify: notify.clone(),
            returned: returned.clone(),
            ask: ask.clone(),
            insert: insert.clone(),
            drafts: drafts.clone(),
            conflicts: conflicts.clone(),
            draft_failed: draft_failed.clone(),
            upload_tag,
        };

        if !self.blocks_dirty {
            let cut = self.current().is_some_and(|hot| hot.projection_cut);
            let end = self.cached_end();
            let mut answer = answer(self.state(None, question, cut, end));
            let Ok(mut bytes) = serde_json::to_vec(&answer) else {
                return Exchange {
                    answer,
                    bytes: b"{}".to_vec(),
                };
            };
            if bytes.len() > ANSWER_MOST {
                self.shed(&mut answer);
                bytes = serde_json::to_vec(&answer).unwrap_or_default();
            }
            self.clear_dirty();
            return Exchange { answer, bytes };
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
                return Exchange {
                    answer,
                    bytes: b"{}".to_vec(),
                };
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
                return Exchange { answer, bytes };
            }
            if budget == 0 {
                // Keep the exchange itself (including a prompt or refusal),
                // not a cut approval or a partial roster passed off as whole.
                self.shed(&mut answer);
                let state = &mut answer.state;
                state.blocks = Some(Vec::new());
                state.earlier_ready = false;
                state.partial = true;
                state.seen_seq = None;
                state.seen_block = None;
                state.seen_due = None;

                let bytes = serde_json::to_vec(&answer).unwrap_or_default();

                return Exchange { answer, bytes };
            }
            budget /= 2;
        }
    }

    /// What gives way when an answer is too large even without blocks: the
    /// heavy sections, said empty rather than passed off as whole. What a
    /// person attached or staged is never emptied here: it is theirs, and not
    /// a section one exchange may pass off as nothing.
    fn shed(&mut self, answer: &mut Answer) {
        let asked = answer.ask.take().map(|ask| ask.name);
        // The words as the log would keep them, so that a name long enough to
        // be cut is still the same saying next time.
        let said = trimmed(match asked {
            Some(name) => format!("{name}: the choices exceed this page's size limit"),
            None => "session details exceed this page's size limit".into(),
        });

        // An answer goes on being too large while the same thing is asked for:
        // the same words are one saying, and the log is not filled with them.
        if self.notice.as_ref().map(|notice| notice.text.as_str()) != Some(said.as_str()) {
            self.tell_problem(said);
        }

        answer.state.question = None;
        if let Some(sessions) = answer.state.sessions.as_mut() {
            sessions.clear();
        }
        for list in [&mut answer.state.known, &mut answer.state.profiles]
            .into_iter()
            .flatten()
        {
            list.clear();
        }
        if let Some(files) = answer.state.loadable.as_mut() {
            files.clear();
        }
        answer.state.notice = self.notice_out();
        answer.state.notices = Some(self.log_out());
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

/// Each shell of the session shown, in its own order: what its commands run
/// through now, and what a change staged for its next request will run them
/// through where that differs from it. A shell the session has not said of
/// itself yet is shown by what is staged for it, with nothing to compare.
fn shell_rows(mirror: &Mirror) -> Vec<ShellOut> {
    let glance = &mirror.glance;
    let shells = lh_view::effective_shells(mirror);
    let home = glance.home.as_deref();

    shells
        .iter()
        .map(|shell| {
            let was = (glance.shells.iter()).find(|was| was.name == shell.name);
            let staged = shell.display(home);
            let now = was.map_or_else(|| staged.clone(), |was| was.display(home));
            let next = (now != staged).then_some(staged);

            ShellOut {
                name: shell.name.clone(),
                // A session that has not said which of its shells take a
                // target has said nothing to hide the command on.
                moves: mirror
                    .runtime
                    .moving_shells
                    .as_ref()
                    .is_none_or(|moving| moving.contains(&shell.name)),
                runs: SettingOut {
                    now: Some(now),
                    next,
                },
            }
        })
        .collect()
}
