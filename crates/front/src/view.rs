//! One view of a session as a value: the core it folds, the screen it shows it
//! on, and the identity it may control. A browser and a terminal both drive it
//! this way; nothing here reads a clock, writes a byte, or holds a host's path.
use crate::{
    Env, Size,
    line::RowKind,
    state::{Core, Local, Program},
};
use lh_core::{
    authority::Question,
    error::Error,
    event::{AuthorityEvent, Event, Snapshot},
    live::Level,
    policy::Approval,
    record::Record,
    time::Moment,
    wire::{self, Recorded},
};
use std::time::Duration;

/// The document contract's schema.
pub const SCHEMA: u32 = 2;

/// A paint receipt, not an authority permission. The host captures it before
/// rendering and confirms it only after those exact controls reach the surface.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Presentation {
    pub epoch: u64,
    pub incarnation: String,
    pub run: u64,
    pub question: u64,
}

/// What a view is, as a value: the session as the core folds it, the screen it
/// is shown on, and the moment it reads the turn at. `now` is given by
/// `tick`, never read: a view that is not told the time shows the turn as it
/// last heard. `Default` is a blank value; `new` builds a view.
#[derive(Default)]
pub struct View {
    pub core: Core,
    pub local: Local,
    pub program: Program,
    pub capabilities: crate::router::Capabilities,
    presentation_epoch: u64,
    presented: Option<Presentation>,
    pub now: Moment,
    /// The authority this view may control. A stale one is refused, never
    /// retargeted, so a late event cannot act on a newer process.
    pub(crate) incarnation: String,
    pub(crate) run: Option<u64>,
    pub(crate) seen: u64,
    pub(crate) connected: bool,
    pub(crate) busy: bool,
    /// The sequences whose text has already returned to the prompt.
    returned: u64,
    pub(crate) recovered: Vec<lh_core::authority::Receipt>,
    /// Latest comparable applied-end disposition; metadata only, never bodies.
    pub(crate) queue_status: Option<(u64, Vec<lh_core::authority::Receipt>)>,
    delivery_ack: Option<crate::projection::DeliveryAck>,
    announced: Option<(bool, bool, bool, String, u64)>,
    reply_generation: u64,
    /// The run whose end this view already drew from a status, so a repeated
    /// status does not end the same turn twice.
    ended: Option<u64>,
    /// The correlation id the last command this view emitted carried.
    pub(crate) next_id: u64,
    /// The `$` word this view asked the host about.
    pub(crate) snippet: Option<(u64, usize, String)>,
    /// The last row id a document poll carried, and the generation it was
    /// built for: a poll carries what follows them, and the whole window
    /// after a rebuild.
    doc_ids: Vec<u64>,
    doc_epoch: u64,
    pub(crate) control_revision: u64,
    /// A semantic page movement for document hosts; native also moves Local.
    pub(crate) scroll_request: Option<Scroll>,
    prompt_revision: u64,
    pub(crate) editor_conflict: bool,
    pub(crate) pending: std::collections::BTreeMap<u64, crate::machine::Pending>,
    /// The live block's generation as the last poll carried it.
    /// The live rows the page holds: their generation and, while calls
    /// run, the spinner's step, so their times grow on the page too.
    doc_live: Option<(u64, u64)>,
    /// The prompt as the last state packet carried it: `text` crosses only
    /// when it changed.
    pub(crate) prompt_held: Option<(String, usize)>,
    /// The highest warning sequence this view has shown: a status carries the
    /// bounded list again, and only what is newer than this is news. The
    /// owner numbers warnings and the server numbers its own notes, so each
    /// count has its own.
    warning_seq: u64,
    note_seq: u64,
    /// The reload in flight, the page replay, older or newer, and a block's
    /// detail refill.
    pub seed: Option<crate::replay::Replay>,
    pub page: Option<crate::replay::Replay>,
    pub(crate) detail: Option<crate::replay::Replay>,
    /// An empty forward interval ended here: only Latest continues it.
    pub forward_end: Option<crate::line::Origin>,
    /// The correlation of the last owner read a page host was asked for.
    pub(crate) reads: u64,
    /// Refusals reseeded since this window last stood still: a bound on a log
    /// that keeps changing, so one action cannot reseed forever.
    pub(crate) stale_attempts: u8,
}

pub(crate) enum Scroll {
    Page { back: bool },
    Latest,
}

impl View {
    /// A view of `env`'s session on a screen of `size`, with its banner built
    /// once and its window the one the environment asked for.
    pub fn new(env: Env, program: Program, size: Size) -> Self {
        let mut local = Local {
            width: usize::from(size.width.max(1)),
            height: usize::from(size.height.max(1)),
            ..Local::default()
        };
        let window = env.budget();
        let mut core = Core::new(env.meta, window);
        if let Err(error) = env.settings.install(&mut core) {
            core.fail(&error);
        }
        core.banner(&mut local, &program);
        let mut view = Self {
            core,
            local,
            program,
            capabilities: crate::router::Capabilities::PAGE,
            connected: true,
            ..Self::default()
        };
        view.rebuilt();
        view
    }
    pub fn size(&self) -> Size {
        Size {
            width: self.local.width.min(usize::from(u16::MAX)) as u16,
            height: self.local.height.min(usize::from(u16::MAX)) as u16,
        }
    }
    pub fn presentation(&self) -> Option<Presentation> {
        let ask = self.core.asking.front()?;
        if self.capabilities != crate::router::Capabilities::PAGE
            && self.local.question != Some((ask.question.run, ask.question.id, self.size()))
        {
            return None;
        }
        (self.connected
            && !ask.answering
            && self.core.prompt.text.is_empty()
            && self.local.pick.is_none()
            && self.local.confirm.is_none()
            && !self.editor_conflict)
            .then(|| Presentation {
                epoch: self.presentation_epoch,
                incarnation: self.incarnation.clone(),
                run: ask.question.run,
                question: ask.question.id,
            })
    }
    pub fn presented(&mut self, presentation: Option<Presentation>) {
        self.presented = presentation.filter(|p| Some(p) == self.presentation().as_ref());
    }
    pub fn invalidate_presentation(&mut self) {
        self.presentation_epoch = self
            .presentation_epoch
            .checked_add(1)
            .expect("presentation epoch exhausted");
        self.presented = None;
    }
    pub(crate) fn consent(&self) -> bool {
        self.presented.is_some() && self.presented == self.presentation()
    }
    pub(crate) fn answer_presented(&mut self, bound: lh_core::keys::Bound) -> crate::state::Action {
        if bound != lh_core::keys::Bound::ApprovalView {
            if !self.consent() {
                return crate::state::Action::None;
            }
            self.invalidate_presentation();
        }
        self.core.answer_bound(bound)
    }
    /// The screen changed: the banner is rebuilt for the new width and height,
    /// and the transcript is wrapped again.
    pub fn resize(&mut self, size: Size) {
        self.invalidate_presentation();
        self.control_revision = self
            .control_revision
            .checked_add(1)
            .expect("view revision exhausted");
        self.local.width = usize::from(size.width.max(1));
        self.local.height = usize::from(size.height.max(1));
        self.core.banner(&mut self.local, &self.program);
    }
    /// The reader did something. A refusal after this is a new situation, not
    /// one more of a run of them that keeps being refused.
    pub fn intent(&mut self) {
        self.stale_attempts = 0;
    }
    pub fn tick(&mut self, now_ms: u64) {
        self.now = Moment::from_millis(now_ms);
    }
    /// Start this view again: nothing shown, nothing controlled. The ids
    /// carry on, so a reply to a command from before the reset matches no
    /// command this view emits after it.
    pub fn reset(&mut self) {
        let prompt = std::mem::take(&mut self.core.prompt);
        let conflict = self.editor_conflict;
        let recovered = std::mem::take(&mut self.recovered);
        let next_id = self.next_id;
        let presentation_epoch = self
            .presentation_epoch
            .checked_add(1)
            .expect("presentation epoch exhausted");
        let doc_epoch = self.doc_epoch + 1;
        let control_revision = self.control_revision + 1;
        let capabilities = self.capabilities;
        let connected = self.connected;
        let generation = self.core.generation.wrapping_add(1);
        let env = Env {
            meta: self.core.meta.clone(),
            window: Some(self.core.budget()),
            settings: crate::env::UiSettings {
                keys: Some(self.core.keys.configured()),
                commands: self
                    .core
                    .aliases
                    .rows()
                    .map(|(alias, name, _)| (alias.to_owned(), name.to_owned()))
                    .collect(),
            },
        };
        *self = Self::new(env, self.program.clone(), self.size());
        self.core.prompt = prompt;
        self.editor_conflict = conflict;
        self.recovered = recovered;
        self.next_id = next_id;
        self.presentation_epoch = presentation_epoch;
        self.doc_epoch = doc_epoch;
        self.control_revision = control_revision;
        self.capabilities = capabilities;
        self.connected = connected;
        // The window's generation carries on: a page rebuilds on a reset, and
        // a counter that started again could not tell.
        self.core.generation = generation;
    }
    /// Fold one authority event. Every event this build knows is handled here;
    /// a newer authority's `Unknown` is ignored rather than failing the stream.
    pub fn apply(&mut self, event: AuthorityEvent) {
        match event {
            AuthorityEvent::UiSettings { keys, commands } => {
                // Changed shortcuts must not spend consent or a first press
                // from the old hints.
                self.invalidate_presentation();
                self.local.armed = None;
                if let Err(error) = (crate::env::UiSettings {
                    keys: Some(keys),
                    commands,
                })
                .install(&mut self.core)
                {
                    self.core.fail(&error);
                }
            }
            AuthorityEvent::Delivery {
                incarnation,
                recipient,
                generation,
                entries,
            } => {
                self.delivery_ack = None;
                let fresh: Vec<_> = entries
                    .iter()
                    .filter(|entry| !self.recovered.contains(&entry.receipt))
                    .cloned()
                    .collect();
                let valid = incarnation == self.incarnation
                    && generation != 0
                    && !entries.is_empty()
                    && entries.len() <= lh_core::input::PENDING_LIMIT
                    && recipient.len() <= 256
                    && incarnation.len() <= 256
                    && entries.iter().all(|entry| {
                        entry.sequence == generation && entry.receipt.client.len() <= 256
                    });
                if !valid || self.recovered.len() + fresh.len() > 4096 {
                    self.core.message = "RecoveryLimit".into();
                } else if let Err(error) = if fresh.is_empty() {
                    Ok(())
                } else {
                    self.core.recover(&fresh)
                } {
                    self.core.fail(&error);
                } else {
                    self.recovered
                        .extend(fresh.into_iter().map(|entry| entry.receipt));
                    self.delivery_ack = Some(crate::projection::DeliveryAck {
                        incarnation,
                        recipient,
                        generation,
                    });
                }
            }
            AuthorityEvent::Snapshot(snapshot) => self.snapshot(&snapshot, false),
            AuthorityEvent::Reset { snapshot } => self.snapshot(&snapshot, true),
            AuthorityEvent::Projection { fragment } => {
                let result = match self.seed {
                    Some(_) => self.give(None, lh_core::projection::Reply::Fragment(fragment)),
                    None => Err(Error::new("ProjectionHead")),
                };
                if let Err(error) = result {
                    self.core.fail(&error);
                }
            }
            AuthorityEvent::Recorded { at, record } => {
                self.seen = at;
                self.fold(record);
            }
            AuthorityEvent::Live { at, position, live } => {
                self.seen = at;
                self.core
                    .followed_live(live.event(), at, position, self.now);
            }
            AuthorityEvent::Meta { facts, auto } => {
                // The authority's facts are the session's, its own name and
                // `--auto` included: a rename here is a rename everywhere.
                self.core.meta = facts;
                self.core.meta.auto = auto;
                self.core.banner(&mut self.local, &self.program);
            }
            AuthorityEvent::Settings(settings) => {
                // The wire's settings are what the session calls itself now;
                // the runtime's frame and launcher stay with the authority.
                self.core.meta.name = settings.name;
                self.core.banner(&mut self.local, &self.program);
            }
            AuthorityEvent::Approval {
                incarnation,
                run,
                id,
                tool_call_id,
                call,
                why,
                child,
            } => {
                self.adopt(&incarnation);
                self.adopt_run(Some(run));
                let mut question = Question::new(id, run, tool_call_id, why);
                question.call = call;
                question.child = child;
                self.core.ask_display(&self.local, question, self.now);
            }
            AuthorityEvent::Resolved {
                incarnation,
                run,
                id,
            } => {
                // A resolve for another authority cannot close this one's
                // question, however late it arrives.
                if incarnation == self.incarnation {
                    self.core.resolved(&self.local, run, id, self.now);
                }
            }
            AuthorityEvent::Returned {
                incarnation,
                sequence,
                text,
            } => {
                self.adopt(&incarnation);
                self.restored(sequence, text);
            }
            AuthorityEvent::Control {
                incarnation,
                run,
                seen,
            } => {
                self.adopt(&incarnation);
                if self.run != run {
                    self.invalidate_presentation();
                }
                self.adopt_run(run);
                self.seen = seen;
            }
            AuthorityEvent::Status {
                status,
                incarnation,
                end,
                run,
                busy,
                warming,
                failure,
                warnings,
                queued,
                returned,
                log_failed,
            } => {
                if queued.len() > lh_core::input::PENDING_LIMIT {
                    self.core.fail(&Error::new("QueueLimit"));
                    return;
                }
                if incarnation != self.incarnation
                    || self
                        .queue_status
                        .as_ref()
                        .is_some_and(|(last, _)| end.is_some_and(|end| end < *last))
                {
                    return;
                }
                self.core.queued_count = Some(queued.len());
                if let Some(end) = end {
                    self.core.reconcile_pending(&queued, end);
                    self.queue_status = Some((end, queued));
                }
                self.core.log_failed = log_failed;
                self.core.warming = warming;
                self.adopt_run(run);
                match busy {
                    true => self.running(),
                    false => self.stopped(),
                }
                self.core.set_status(status, self.now);
                for warning in warnings {
                    // A warning is news, not history: it shows once, in the
                    // status line, and only when it is newer than the last.
                    if self.warned(Level::Warning, warning.seq) {
                        self.core.message.clone_from(&warning.text);
                        self.core.alert(&warning.text);
                    }
                }
                for entry in returned {
                    self.restored(entry.sequence, entry.text);
                }
                if let Some(failure) = failure
                    && self.ended != Some(failure.run)
                {
                    self.ended = Some(failure.run);
                    self.failed(&failure);
                }
            }
            AuthorityEvent::Notice(notice) => {
                if self.warned(notice.level, notice.seq) {
                    match notice.level {
                        Level::Warning => self.core.alert(&notice.text),
                        Level::Detail => self.core.note(&notice.text),
                    }
                }
            }
            AuthorityEvent::Transport {
                connected,
                retry_ms,
                refused,
            } => {
                if self.connected != connected {
                    self.invalidate_presentation();
                }
                self.connected = connected;
                self.core.message = match (refused, connected) {
                    (Some(refused), _) => format!("refused: {refused}"),
                    (None, true) => "connected".into(),
                    (None, false) => match retry_ms {
                        Some(ms) => format!("reconnecting in {}s", ms / 1000),
                        None => "reconnecting…".into(),
                    },
                };
            }
            AuthorityEvent::Unknown(_) => {}
        }
    }
    /// Terminal projection of the same logical document and UI state. The grid
    /// carries only styled spans/fill/cursor; semantic actions stay in the View.
    pub fn frame(&mut self) -> crate::grid::Frame<'static> {
        let frame = self.core.frame(&mut self.local, self.now, &self.program);
        crate::grid::Frame::from_lines(frame.size, frame.rows, frame.cursor)
    }
    /// The document this page draws, as one poll: what the window holds, or
    /// what follows the last poll, the window's first id, and the live rows
    /// when they changed. `gen` changes on a rebuild, and a page that sees it
    /// change drops every element it holds.
    pub fn doc(&mut self) -> crate::Doc {
        use crate::projection::{Doc, DocRow};
        // Row contents are immutable after assignment. Only bounded id metadata
        // is retained, not another transcript/text window.
        let old: Vec<_> = self
            .doc_ids
            .iter()
            .copied()
            .filter(|id| *id >= self.core.window_first)
            .collect();
        let rows = self.core.window();
        let common = old
            .iter()
            .zip(rows)
            .take_while(|(id, row)| **id == row.id)
            .count();
        let first_changed = old
            .get(common)
            .copied()
            .or_else(|| rows.get(common).map(|row| row.id));
        let patch = (common..rows.len())
            .map(|index| {
                let row = &rows[index];
                let mut projected = DocRow::new(row);
                projected.joins = index > 0 && crate::grid::continues(&rows[index - 1], row);
                projected.fold = self.core.is_header(row.id);
                if projected.fold
                    || matches!(
                        &row.kind,
                        RowKind::Call {
                            artifact: Some(_),
                            ..
                        }
                    )
                {
                    projected.action = Some(crate::Act::Open { id: row.id });
                }
                projected.revision = self.core.display.map(|d| d.0);
                projected.live_source = row
                    .origin
                    .filter(|o| o.index == u64::MAX)
                    .and_then(|_| self.core.live_source());
                projected
            })
            .collect();
        self.doc_ids = rows.iter().map(|row| row.id).collect();
        let step = match self.core.calls.is_empty() {
            true => 0,
            false => self.now.millis() / crate::state::SPIN.as_millis() as u64,
        };
        let live = if self.doc_live == Some((self.core.live_gen, step)) {
            None
        } else {
            self.doc_live = Some((self.core.live_gen, step));
            let rows = self.core.tail(self.now);
            let rows = rows.iter().map(|row| {
                let mut projected = DocRow::new(row);
                if self.core.is_header(row.id) {
                    projected.fold = true;
                    projected.action = Some(crate::Act::Open { id: row.id });
                }
                projected
            });
            Some(rows.collect())
        };
        Doc {
            schema: SCHEMA,
            r#gen: self.doc_epoch,
            first_changed,
            window_first: self.core.window_first,
            detached: self.core.detached,
            older: self
                .core
                .origin()
                .filter(|at| !self.core.exhausted && at.position() != (0, 0, 0))
                // A frozen provisional rank is not a canonical read seam once
                // its live capability is revoked. Latest can reseed it.
                .filter(|at| at.index != u64::MAX || self.core.live_source().is_some())
                .is_some_and(|_| self.core.display.is_some()),
            newer: self.doc_newer(),
            live_gen: self.core.live_gen,
            earlier: self.core.earlier().map(|l| l.text()),
            rows: patch,
            live,
        }
    }
    /// The newer seam a detached window offers, until Latest alone continues.
    pub(crate) fn doc_newer(&self) -> bool {
        self.core
            .newer_origin()
            .filter(|o| self.core.detached && self.forward_end != Some(*o))
            .filter(|o| o.index != u64::MAX || self.core.live_source().is_some())
            .is_some_and(|_| self.core.display.is_some())
    }
    pub fn state(&mut self) -> crate::Ui {
        use crate::projection::*;
        let draft = self.core.prompt.text.clone();
        let cursor = self.core.prompt.cursor;
        let changed = self.prompt_held.as_ref() != Some(&(draft.clone(), cursor));
        if changed {
            self.prompt_revision += 1;
            self.prompt_held = Some((draft.clone(), cursor));
        }
        let stale = !self.connected;
        let approval = self.core.asking.front().map(|ask| {
            let in_flight = ask.answering;
            Ask {
                id: ask.question.id,
                run: ask.question.run,
                further: self.core.asking.len().saturating_sub(1),
                further_label: match self.core.asking.len().saturating_sub(1) {
                    0 => String::new(),
                    1 => "1 more approval waiting".into(),
                    n => format!("{n} more approvals waiting"),
                },
                lines: self.core.approval_lines().iter().map(runs).collect(),
                stale: stale || in_flight,
                explanation: if stale {
                    "reconnecting; this answer is unavailable"
                } else if in_flight {
                    "answer pending; waiting for authority"
                } else {
                    ""
                }
                .into(),
                choices: [
                    ("allow once", Approval::AllowOnce),
                    ("deny", Approval::Deny),
                ]
                .into_iter()
                .map(|(label, choice)| Choice {
                    label: label.into(),
                    action: crate::Act::Answer {
                        incarnation: self.incarnation.clone(),
                        run: ask.question.run,
                        id: ask.question.id,
                        choice,
                    },
                })
                .collect(),
            }
        });
        let labels = Labels::default();
        let current = (
            self.connected,
            self.busy,
            approval.is_some(),
            self.core.message.clone(),
            self.reply_generation,
        );
        let announce = self.announced.as_ref().and_then(|old| {
            if old.0 != current.0 {
                Some(
                    if current.0 {
                        labels.connected
                    } else {
                        labels.reconnecting
                    }
                    .to_owned(),
                )
            } else if !old.2 && current.2 {
                Some(labels.waiting.to_owned())
            } else if old.1 && !current.1 {
                Some(labels.finished.to_owned())
            } else if old.4 != current.4 {
                Some("reply received".to_owned())
            } else if old.3 != current.3 && !current.3.is_empty() {
                Some(current.3.clone())
            } else {
                None
            }
        });
        self.announced = Some(current);
        let elapsed_ms = self
            .core
            .since
            .map(|since| self.now.since(since))
            .unwrap_or(0);
        let target = self.run.map(|run| (self.incarnation.as_str(), run));
        let phase = self
            .core
            .phase_token(Duration::from_millis(elapsed_ms), target);
        let tokens = self.core.status_tokens(
            self.local.pick.is_some() || self.local.confirm.is_some(),
            self.queued_hint_action(),
        );
        let send = if self.core.prompt.text.trim().is_empty()
            && self.core.queued_len() > 0
            && self.local.pick.is_none()
            && let Some((incarnation, run)) = target
        {
            crate::Act::SendNow {
                incarnation: incarnation.into(),
                run,
            }
        } else {
            crate::Act::Send
        };
        let meta = &self.core.meta;
        let exact = |usage: &lh_core::usage::UsageTotal| {
            if usage.complete {
                usage.prompt.checked_add(usage.completion)
            } else {
                None
            }
        };
        let turn = exact(&self.core.turn);
        let total = exact(&self.core.usage);
        let count = |value: Option<u64>| value.map_or_else(|| "unknown".into(), |n| n.to_string());
        Ui {
            schema: SCHEMA,
            presentation: self.presentation(),
            r#gen: self.doc_epoch,
            title: self.title(),
            banner: self.local.head.iter().map(runs).collect(),
            identity: Target {
                incarnation: self.incarnation.clone(),
                run: self.run,
                seen: self.seen,
            },
            session: Session {
                program: self.program.name.to_string(),
                title: self.program.title.to_string(),
                version: self.program.version.to_string(),
                id: meta.id.clone(),
                name: meta.name.clone(),
                head: meta.head.clone(),
                shell: meta.shell.clone(),
                compact_at: meta.compact_at,
                auto: meta.auto,
                http: meta.http,
                colors: meta.colors.as_ref().and_then(|c| page_colors(c, &meta.id)),
            },
            turn: Turn {
                busy: self.busy,
                elapsed_ms,
            },
            status: phase.into_iter().chain(tokens).collect(),
            message: self.core.message.clone(),
            connection: self.connected,
            usage: Usage {
                turn,
                total,
                label: format!("{}/{}", count(turn), count(total)),
            },
            prompt: Prompt {
                conflict: self.editor_conflict,
                changed,
                revision: self.prompt_revision,
                text: changed.then_some(draft),
                cursor,
                limit: crate::prompt::INPUT_LIMIT,
            },
            queued: Queue {
                count: self.core.queued_len(),
            },
            approval,
            pick: self
                .local
                .pick
                .as_ref()
                .map(|p| p.state(self.control_revision)),
            delivery_ack: if self.editor_conflict {
                None
            } else {
                self.delivery_ack.clone()
            },
            send,
            can_send: self.connected
                && !self.editor_conflict
                && !self.incarnation.is_empty()
                && !self.core.log_failed,
            labels,
            bound: self.captured_keys(),
            announce,
        }
    }
    pub fn step(&mut self, message: crate::Msg) -> crate::Packet {
        let commands = self.dispatch(message);
        crate::Packet {
            commands,
            doc: self.doc(),
            ui: self.state(),
        }
    }
    /// Shared title state; hosts choose only how to install it.
    pub fn title(&self) -> String {
        let name = match self.core.meta.name.as_deref() {
            Some(name) => format!("{} · {}", self.program.name, crate::line::safe(name)),
            None => self.program.name.to_string(),
        };
        if self.core.asking() {
            format!("{name} · waiting")
        } else if self.busy || self.core.activity.is_some() {
            format!("{name} · running")
        } else if self.ended.is_some() {
            format!("{name} · finished")
        } else {
            name
        }
    }
    /// Show a warning or a note once: `true` when its sequence is newer than
    /// the newest of its kind this view has shown, and the highest is kept
    /// either way. Sequence 0 is a snapshot's own line, sent once with it.
    fn warned(&mut self, level: Level, seq: u64) -> bool {
        let last = match level {
            Level::Warning => &mut self.warning_seq,
            Level::Detail => &mut self.note_seq,
        };
        if seq == 0 {
            return true;
        }
        if seq <= *last {
            return false;
        }
        *last = seq;
        true
    }
    /// The run this view shows. A clock belongs to one run: a different run
    /// is timed from when this view hears of it, not from the one before.
    fn adopt_run(&mut self, run: Option<u64>) {
        if self.run != run {
            self.run = run;
            self.core.since = None;
        }
    }
    /// The authority this view hears from now. A new one counts its returned
    /// prompts and warnings from the start again, so what an older one
    /// already said is forgotten rather than taken for this one's.
    fn adopt(&mut self, incarnation: &str) {
        if self.incarnation != incarnation {
            self.core.release_text_replay();
            self.page = None;
            self.invalidate_presentation();
            self.incarnation = incarnation.to_owned();
            // Questions and terminal geometry belong to the old incarnation,
            // even when the replacement reuses the same numeric run/id pair.
            // So does the moment a running turn was timed from: a run id is
            // not unique across authorities.
            self.core.since = None;
            self.core.answered();
            self.local.question = None;
            self.local.confirm = None;
            self.local.armed = None;
            self.pending.clear();
            self.core.pending(Vec::new());
            self.core.queued_count = None;
            self.queue_status = None;
            self.delivery_ack = None;
            self.returned = 0;
            self.warning_seq = 0;
            self.note_seq = 0;
        }
    }
    /// A bounded snapshot, or a reset's: discard what was shown and start from
    /// what the authority says it holds.
    fn snapshot(&mut self, snapshot: &Snapshot, reset: bool) {
        self.invalidate_presentation();
        // A document reseed is neither admission disposition nor completion of
        // a private rewind return, which can arrive before or after this seed.
        // Other surface effects stay fenced. Msg::Reset and a new incarnation
        // still discard every correlation. Rewind retains an id, not a body.
        self.pending.retain(|_, pending| {
            snapshot.incarnation == self.incarnation
                && matches!(
                    pending,
                    crate::machine::Pending::Submit(_) | crate::machine::Pending::Rewind
                )
        });
        self.delivery_ack = None;
        self.adopt(&snapshot.incarnation);
        // The turn this view already times keeps its clock: a reset of the
        // same run is the window moving, not the turn starting over.
        let since = self
            .core
            .since
            .filter(|_| snapshot.busy && snapshot.run == self.run);
        self.adopt_run(snapshot.run);
        self.core.set_status(snapshot.status.clone(), self.now);
        self.seen = snapshot.seen;
        self.busy = snapshot.busy;
        self.ended = None;
        // The head reloads as the terminal's does; the records after it fold
        // one by one.
        if let Err(error) = self.reseed(snapshot.head.clone(), None, since) {
            self.core.fail(&error);
        }
        if reset {
            self.core.note("the view was reset");
        }
    }
    /// End the turn here: the view's own `busy` and the core's phase and
    /// timing go together, so neither outlives the other.
    pub fn end_turn(&mut self) {
        self.busy = false;
        self.core.end_turn();
    }
    pub(crate) fn fold(&mut self, record: Recorded) {
        if matches!(&record, Recorded::Message { message } if message.role == lh_core::conversation::Role::Assistant && message.content.as_deref().is_some_and(|text| !text.trim().is_empty()))
        {
            self.reply_generation = self.reply_generation.wrapping_add(1);
        }
        let turns = matches!(record, Recorded::Started { .. });
        let ends = matches!(record, Recorded::Done(_));
        self.core.followed_display(record, self.seen, self.now);
        if turns {
            self.running();
        }
        if ends {
            // The turn it timed is over: no later word on this run may take
            // the moment it began for its own.
            self.end_turn();
        }
    }
    /// The run this view shows ended: nothing times it, nothing pins the
    /// transcript to it, and no phase or running call stays on screen, even
    /// when the run left no `Done` to say so.
    pub(crate) fn stopped(&mut self) {
        self.end_turn();
        self.core.unanswered();
    }
    /// A turn runs, in another view: this one knows it runs, not what its model
    /// is doing, and times it from when it heard.
    pub(crate) fn running(&mut self) {
        self.busy = true;
        self.core.following = true;
        // The first word of this run times it: a run that changed had its
        // moment cleared with it.
        if self.core.since.is_none() {
            self.core.since = Some(self.now);
        }
    }
    /// Text the authority did not send comes back to the prompt, once per
    /// sequence, however often a status repeats it.
    fn restored(&mut self, sequence: u64, text: String) {
        // The owner re-sequences late claims above this recipient's cursor
        // and sorts each delivery. Match its bounded high-water contract,
        // rather than retaining every return id for the view's whole life.
        if sequence > self.returned {
            self.returned = sequence;
            self.core.returned(vec![text]);
        }
    }
    /// The run that ended, as a status reports it when the log holds no `Done`
    /// of its own: its record ends the turn on screen, and the failure's name
    /// goes on the status line.
    fn failed(&mut self, failure: &wire::Failed) {
        if !failure.recorded
            && let Some(done) = &failure.done
        {
            self.core.update(
                Event::Record(Record::Done {
                    outcome: done.outcome,
                    error: done.error.clone(),
                    detail: done.detail.clone(),
                    at: None,
                    timing: done.timing.clone(),
                }),
                self.now,
            );
        }
        let result = failure.result();
        self.core.finished(&result);
        self.end_turn();
    }
    /// The window was replaced: its replays end, and a document host draws
    /// it whole again.
    pub(crate) fn rebuilt(&mut self) {
        self.page = None;
        self.detail = None;
        self.forward_end = None;
        self.doc_ids.clear();
        self.doc_live = None;
        self.doc_epoch += 1;
    }
}

/// The colours a page starts from: only RGB crosses, since a palette index
/// belongs to the terminal that draws it. The accent is the one the session's
/// id picks, as in the terminal, so every view of one session wears the same.
fn page_colors(
    colors: &lh_core::color::Colors,
    id: &str,
) -> Option<std::collections::BTreeMap<String, String>> {
    let rgb: std::collections::BTreeMap<_, _> = [
        ("accent", colors.accent.pick(id)),
        ("foreground", colors.foreground),
        ("secondary", colors.secondary),
        ("background", colors.background),
    ]
    .into_iter()
    .filter_map(|(name, color)| Some((name.to_owned(), color.hex()?)))
    .collect();
    (!rgb.is_empty()).then_some(rgb)
}

#[cfg(test)]
mod view_tests {
    use super::*;
    use crate::line::{Line, Origin, Part, Row, Style};
    use lh_core::authority::{Notice, Receipt, Returned};
    use lh_core::conversation::{Message, Role};
    use lh_core::keys::{Code, Key};
    use lh_core::live::{Chunk, Kind as Live, Phase};
    use lh_core::meta::Meta;
    use lh_core::projection::{self, Fragment, LiveLine, LivePosition, Read, Reply, Source};
    use lh_core::record::{Attempt, Outcome};
    use lh_core::usage::{Usage, UsageTotal};
    use lh_core::wire::{Done, RecordedMessage, RecordedSettings};

    fn wired(role: Role, text: impl Into<String>) -> Recorded {
        let message = RecordedMessage::from(&Message::text(role, text.into())).into_owned();
        Recorded::Message { message }
    }
    fn head(end: u64, records: u64, revision: [u64; 2]) -> lh_core::Head {
        lh_core::Head {
            end,
            records,
            total_records: records,
            revision,
            ..Default::default()
        }
    }
    fn src(start: u64, end: u64, slot: u64) -> Source {
        Source { start, end, slot }
    }
    fn frag(
        value: &impl serde::Serialize,
        revision: [u64; 2],
        index: u64,
        source: Source,
        offset: u64,
    ) -> Fragment {
        projection::fragment(value, revision, index, source, offset).unwrap()
    }
    fn seeded(window: usize, head: &lh_core::Head, records: &[(&Recorded, Source)]) -> View {
        let mut page = view();
        page.core.window = window;
        page.core.seed_begin(&mut page.local, head, &page.program);
        for (index, (wire, source)) in records.iter().enumerate() {
            let index = head.first + index as u64;
            page.core
                .seed_display((*wire).clone(), head, index, *source, page.now);
        }
        page.core.seed_end(head, None);
        page
    }
    fn delta(at: u64, content: String) -> LiveLine {
        let live = Live::Delta {
            kind: Chunk::Text,
            content,
            elapsed_ms: None,
        };
        LiveLine { at, live }
    }
    fn follow(page: &mut View, line: &LiveLine) -> u64 {
        let end = serde_json::to_vec(line).unwrap().len() as u64 + 1;
        let position = LivePosition {
            run: 3,
            start: 0,
            end,
        };
        let event = line.live.clone().event();
        page.core.followed_live(event, line.at, position, page.now);
        end
    }
    fn prepend_canonical(page: &mut View, text: String) {
        let mut row = Row::new(0, RowKind::User, Line::raw(Style::User, text));
        row.origin = Some(Origin {
            index: 0,
            row: 0,
            part: 0,
            source: Source::default(),
        });
        row.part = Part {
            start: 0,
            end: 1024,
            total: 1024,
        };
        let mut older = Core::default();
        older.body = vec![row].into();
        page.core.prepend(older, 0);
    }

    /// This drives the actual fragmented portable adapter. A cache hit must
    /// finish at Head; a host has no reason to send another payload afterward.
    pub(super) fn replay_page_parts(
        page: &mut View,
        wire: &Recorded,
        source: Source,
    ) -> (usize, usize) {
        replay_page_records(page, &[(wire, source)])
    }
    fn replay_page_records(page: &mut View, records: &[(&Recorded, Source)]) -> (usize, usize) {
        let (mut payloads, mut decodes) = (0, 0);
        while let Some(Read::Record {
            revision,
            index,
            offset,
        }) = page.need()
        {
            let (wire, source) = records[index as usize];
            let part = frag(wire, revision, index, source, offset);
            payloads += 1;
            decodes += usize::from(part.next.is_none());
            give(page, part).unwrap();
        }
        (payloads, decodes)
    }
    pub(super) fn begin(page: &mut View, head: &lh_core::Head, newer: bool) {
        assert!(page.page(newer, true).unwrap());
        if let Some(Read::Before { .. } | Read::After { .. }) = page.need() {
            page.give(None, Reply::Head(Box::new(head.clone())))
                .unwrap();
        }
    }
    fn give(page: &mut View, fragment: Fragment) -> lh_core::error::Result<()> {
        page.give(None, Reply::Fragment(fragment))
    }
    fn indexed_page() -> (View, lh_core::Head, Recorded, Source) {
        let text = format!("{}\n", crate::text_replay::tests::MARKDOWN).repeat(2000);
        let wire = wired(Role::Assistant, text);
        let head = head(900_000, 1, [7, 11]);
        let source = src(37, head.end, 2);
        let mut page = seeded(1536, &head, &[(&wire, source)]);
        let stats = page.core.text_replay_stats();
        assert!(stats.is_none(), "warm attach never indexes speculatively");
        begin(&mut page, &head, false);
        let (payloads, decodes) = replay_page_parts(&mut page, &wire, source);
        assert!(
            payloads > 1,
            "exercise real multi-fragment JSON/UTF-8 decoding"
        );
        assert_eq!(decodes, 1, "one decode starts the active source");
        assert!(page.core.text_replay_stats().is_some());
        (page, head, wire, source)
    }
    fn assert_bounded(page: &View, window: usize) {
        assert!(page.core.body_bytes <= window);
        assert!(page.core.row_metadata_bytes() <= 4 * 1024 * 1024);
        assert!(page.core.body.len() <= 8192);
    }
    fn assert_indexed_literals(page: &View, source: Source) {
        assert_bounded(page, 1536);
        for row in page.core.window() {
            if let Some(at) = row.origin {
                assert_eq!((at.index, at.source, at.part), (0, source, 0));
                assert_eq!(row.part.start, 0);
                crate::text_replay::tests::markdown_literal(row, at.row % 10);
            } else {
                assert_eq!(row.kind, RowKind::Paragraph);
                assert!(row.line.0.is_empty(), "only real spacing may lack a source");
            }
        }
    }
    fn part(row: &Row) -> (u64, u64, u64) {
        (row.part.start, row.part.end, row.part.total)
    }
    #[test]
    fn canonical_pages_move_one_decode_and_index_with_bounded_parser_work_and_literal_rows() {
        let (mut page, head, wire, source) = indexed_page();
        let (initial, allocation) = page.core.text_replay_stats().unwrap();
        assert_eq!(initial.indexes, 1);
        let mut visits = 0;
        for newer in [false, true, false, true] {
            for _ in 0..12 {
                assert_indexed_literals(&page, source);
                let seam = page.core.seam(newer).unwrap();
                let visible = page.core.body.len().clamp(256, 8192);
                let before = page.core.text_replay_stats().unwrap().0;
                begin(&mut page, &head, newer);
                assert!(
                    page.page.is_none(),
                    "Head alone completes a within-source page"
                );
                let parts = replay_page_parts(&mut page, &wire, source);
                assert_eq!(parts, (0, 0), "no extra Record payloads/decode");
                let (after, moved) = page.core.text_replay_stats().unwrap();
                assert_eq!(moved, allocation, "move, never copy/redecode the source");
                assert_eq!(after.indexes, 1, "never rebuild the active source index");
                assert_eq!(after.restores, before.restores + 1);
                assert!(
                    after.lines - before.lines <= 2 * (visible + 256 + 2),
                    "bounded requested interval + checkpoint lookback"
                );
                let current = page.core.seam(newer).unwrap().position();
                assert_eq!(current > seam.position(), newer);
                assert_ne!(current, seam.position());
                let exhausted = page.core.exhausted;
                assert!(
                    !exhausted,
                    "a cached partial page is not complete owner coverage"
                );
                assert_eq!(page.core.before_index(page.core.origin().unwrap()), 1);
                visits += 1;
            }
        }
        let final_counts = page.core.text_replay_stats().unwrap().0;
        assert_eq!(final_counts.restores, visits);
        assert!(
            final_counts.lines - initial.lines < visits * initial.lines / 4,
            "whole-prefix replay must fail"
        );
        assert_indexed_literals(&page, source);
    }
    #[test]
    fn cached_row_zero_keeps_the_user_entrance_without_another_decode_or_index() {
        let user = wired(Role::User, "U");
        let assistant = wired(
            Role::Assistant,
            format!("first\n{}", "continuation\n".repeat(512)),
        );
        let user_source = src(17, 64, 0);
        let source = src(64, 900_000, 1);
        let records = [(&user, user_source), (&assistant, source)];
        let head = head(source.end, 2, [7, 11]);
        let mut page = seeded(1536, &head, &records);
        let seam = page.core.origin().unwrap();
        assert_eq!(seam.index, 1);
        assert!(seam.row > 0);
        begin(&mut page, &head, false);
        let decodes = replay_page_records(&mut page, &records).1;
        assert_eq!(decodes, 2, "user context and one assistant decode");
        let (initial, allocation) = page.core.text_replay_stats().unwrap();
        assert_eq!(initial.indexes, 1);
        while page.core.origin().unwrap().row != 0 {
            let seam = page.core.origin().unwrap();
            assert_eq!(seam.index, 1);
            begin(&mut page, &head, false);
            assert!(
                page.page.is_none(),
                "cached row zero must finish at Head too"
            );
            assert_eq!(replay_page_records(&mut page, &records), (0, 0));
            assert!(page.core.origin().unwrap().position() < seam.position());
            let (counts, moved) = page.core.text_replay_stats().unwrap();
            assert_eq!(counts.indexes, 1);
            assert_eq!(moved, allocation);
            assert!(page.core.body_bytes <= 1536);
            assert!(page.core.row_metadata_bytes() <= 4 * 1024 * 1024);
        }
        let origin = Origin {
            index: 1,
            row: 0,
            part: 0,
            source,
        };
        assert_eq!(page.core.origin(), Some(origin));
        assert_eq!(page.core.window()[0].origin, None);
        assert_eq!(page.core.window()[0].text(), "");
        let unsourced = page
            .core
            .window()
            .iter()
            .filter(|row| row.origin.is_none())
            .count();
        assert_eq!(unsourced, 1);
        // The following ordinary replay filters the assistant's entrance;
        // the cached page must already own its sole blank before row zero.
        begin(&mut page, &head, false);
        assert!(page.page.is_some());
        assert_eq!(replay_page_records(&mut page, &records).1, 2);
        let rows = page.core.window();
        let first: Vec<_> = rows.iter().take(3).map(Row::text).collect();
        assert_eq!(first, ["U", "", "first"]);
        assert_eq!(rows[0].kind, RowKind::User);
        let user_origin = Origin {
            index: 0,
            source: user_source,
            ..origin
        };
        assert_eq!(rows[0].origin, Some(user_origin));
        assert_eq!(part(&rows[0]), (0, 1, 1));
        assert_eq!(rows.iter().filter(|row| row.origin.is_none()).count(), 1);
        assert_eq!(rows[1].origin, None);
        assert_eq!(rows[1].kind, RowKind::Paragraph);
        assert_eq!(part(&rows[1]), (0, 0, 0));
        for (ordinal, row) in rows.iter().skip(2).enumerate() {
            let literal = if ordinal == 0 {
                "first"
            } else {
                "continuation"
            };
            assert_eq!(row.text(), literal);
            let row_origin = Origin {
                row: ordinal as u64,
                ..origin
            };
            assert_eq!(row.origin, Some(row_origin));
            let len = literal.len() as u64;
            assert_eq!(part(row), (0, len, len));
        }
    }
    #[test]
    fn first_forward_index_adopts_a_partial_source_before_assembling_the_next_record() {
        let (mut page, mut head, wire, source) = indexed_page();
        for _ in 0..4 {
            begin(&mut page, &head, false);
            assert!(page.page.is_none());
        }
        page.core.release_text_replay();
        head.records = 2;
        head.total_records = 2;
        let seam = page.core.newer_origin().unwrap();
        begin(&mut page, &head, true);
        let mut decodes = 0;
        while let Some(Read::Record { index, offset, .. }) = page.need() {
            let message = "never assemble a second source beside retained text scratch";
            assert_eq!(index, 0, "{message}");
            let part = frag(&wire, head.revision, index, source, offset);
            decodes += usize::from(part.next.is_none());
            give(&mut page, part).unwrap();
        }
        assert_eq!(decodes, 1);
        assert!(page.core.text_replay_stats().is_some());
        assert!(!page.core.exhausted);
        assert!(page.core.newer_origin().unwrap().position() > seam.position());
        for _ in 0..2 {
            begin(&mut page, &head, true);
            assert!(
                page.page.is_none(),
                "reuse the forward-built index without another decode"
            );
            assert_eq!(page.core.text_replay_stats().unwrap().0.indexes, 1);
        }
    }

    #[test]
    fn canonical_index_and_unused_row_slots_share_the_original_metadata_allowance() {
        // Text alone fits easily; many independent spans fill METADATA first.
        let text = format!("{}\n", "**x** ".repeat(64)).repeat(2400);
        assert!(text.len() <= lh_core::conversation::TEXT_LIMIT);
        let wire = wired(Role::Assistant, text);
        let head = head(2_000_000, 1, [4, 9]);
        let source = src(19, head.end, 6);
        let mut page = seeded(4 * 1024 * 1024, &head, &[(&wire, source)]);
        assert!(page.core.row_metadata_bytes() > 3 * 1024 * 1024);
        let seam = page.core.origin().unwrap();
        assert!(
            seam.row > 0,
            "exercise metadata-driven eviction, not all rows fitting"
        );
        begin(&mut page, &head, false);
        assert_eq!(replay_page_parts(&mut page, &wire, source).1, 1);
        let (_, allocation) = page.core.text_replay_stats().unwrap();
        for newer in [false, true] {
            begin(&mut page, &head, newer);
            assert!(page.page.is_none());
            assert_eq!(page.core.budget(), 4 * 1024 * 1024);
            assert_bounded(&page, 4 * 1024 * 1024);
            assert_eq!(page.core.text_replay_stats().unwrap().1, allocation);
            let exhausted = page.core.exhausted;
            assert!(
                !exhausted,
                "a local row-zero page does not complete the owner interval"
            );
        }
    }

    #[test]
    fn canonical_cached_pages_cut_the_boundary_row_in_rendered_utf8_bytes() {
        let rendered = "é\\u{1}中";
        let wire = wired(Role::Assistant, "é\u{1}中\n".repeat(4096));
        let head = head(40_000, 1, [3, 8]);
        let source = src(29, head.end, 4);
        let mut page = seeded(16, &head, &[(&wire, source)]);
        begin(&mut page, &head, false);
        assert_eq!(replay_page_parts(&mut page, &wire, source).1, 1);
        assert!(page.core.text_replay_stats().is_some());
        let mut byte_cuts = 0;
        for newer in [false, true] {
            for _ in 0..16 {
                let seam = page.core.seam(newer).unwrap();
                byte_cuts += usize::from(seam.part != 0);
                begin(&mut page, &head, newer);
                assert!(page.page.is_none());
                assert!(page.core.body_bytes <= 16);
                assert!(page.core.row_metadata_bytes() <= 4 * 1024 * 1024);
                for row in page.core.window() {
                    let at = row.origin.expect("only literal text pieces");
                    assert_eq!((at.index, at.source, at.part), (0, source, row.part.start));
                    assert_eq!(row.part.total, rendered.len() as u64);
                    let piece = &rendered[row.part.start as usize..row.part.end as usize];
                    assert_eq!(row.text(), piece);
                }
                // A later piece of a row joins the piece before it.
                let doc = page.doc();
                let window = page.core.window();
                for row in &doc.rows {
                    let index = window.iter().position(|kept| kept.id == row.id).unwrap();
                    assert_eq!(row.joins, index > 0 && row.part.start > 0);
                }
                for pair in window.windows(2) {
                    let (a, b) = (&pair[0], &pair[1]);
                    let (left, right) = (a.origin.unwrap(), b.origin.unwrap());
                    if left.row == right.row {
                        assert_eq!(a.part.end, b.part.start, "no byte hole within a source row");
                    } else {
                        assert_eq!(right.row, left.row + 1, "no missing logical row");
                        assert_eq!(a.part.end, a.part.total);
                        assert_eq!(b.part.start, 0);
                    }
                }
                assert_eq!(page.core.text_replay_stats().unwrap().0.indexes, 1);
            }
        }
        assert!(
            byte_cuts > 0,
            "exercise rendered-byte cuts, not only logical row cuts"
        );
    }

    #[test]
    fn canonical_cache_rejects_stale_source_revision_and_results_and_releases_on_lifecycle_changes()
    {
        let (mut page, head, wire, source) = indexed_page();
        begin(&mut page, &head, false);
        let rows = page.core.body.clone();
        give(&mut page, frag(&wire, head.revision, 0, source, 0)).unwrap();
        assert_eq!(
            page.core.body, rows,
            "late payload cannot append after cached adoption"
        );
        assert!(page.core.text_replay_stats().is_some());
        let mut stale = head.clone();
        stale.revision[1] += 1;
        let current = page.core.origin().unwrap();
        let error = page
            .core
            .canonical_page(&stale, current, false)
            .err()
            .unwrap();
        assert_eq!(error.name(), "ProjectionHead");
        assert!(page.core.text_replay_stats().is_none());
        assert_eq!(page.core.body, rows);

        let (mut page, head, _, _) = indexed_page();
        for row in page.core.body.iter_mut() {
            if let Some(at) = &mut row.origin {
                at.source.slot += 1;
            }
        }
        let current = page.core.origin().unwrap();
        assert!(
            page.core
                .canonical_page(&head, current, false)
                .unwrap()
                .is_none()
        );
        let stats = page.core.text_replay_stats();
        assert!(stats.is_none(), "full Source, not just ordinal, keys reuse");

        let (mut page, head, _, _) = indexed_page();
        page.core.seed_begin(&mut page.local, &head, &page.program);
        let stats = page.core.text_replay_stats();
        assert!(stats.is_none(), "Latest/reseed releases source and marks");
        let (mut page, _, _, _) = indexed_page();
        page.core.update(Event::Reset, page.now);
        assert!(page.core.text_replay_stats().is_none());
        let (mut page, _, _, _) = indexed_page();
        page.reset();
        assert!(page.core.text_replay_stats().is_none());
        let (mut page, _, _, _) = indexed_page();
        let started = Recorded::Started { at_ms: 1 };
        page.core.followed_display(started, 900_001, page.now);
        let stats = page.core.text_replay_stats();
        assert!(
            stats.is_none(),
            "record transition releases before the next source"
        );
    }

    #[test]
    fn browser_older_fragments_stage_until_complete_and_reject_an_intervening_revision() {
        let record = Record::Message {
            input: None,
            message: Message::text(Role::User, "é中".repeat(14_000)),
        };
        let wire = Recorded::from_record(&record).unwrap();
        let head = head(100_500, 1, [3, 5]);
        let source = src(29, 100_500, 1);
        let mut view = seeded(97, &head, &[(&wire, source)]);
        view.core.prompt.set("draft é".into());
        view.core.prompt.cursor = 2;
        let old = view.core.body.clone();
        let seam = view.core.origin().unwrap();
        begin(&mut view, &head, false);
        let first = frag(&wire, head.revision, 0, source, 0);
        let offset = first.next.unwrap();
        give(&mut view, first).unwrap();
        assert_eq!(
            view.core.body, old,
            "a partial JSON source is not an adopted window"
        );
        give(&mut view, frag(&wire, head.revision, 0, source, offset)).unwrap();
        assert!(view.core.body_bytes <= 97);
        assert!(view.core.origin().unwrap().part < seam.part);
        assert_eq!(view.core.prompt.text, "draft é");
        assert_eq!(view.core.prompt.cursor, 2);
        let old = view.core.body.clone();
        begin(&mut view, &head, false);
        give(&mut view, frag(&wire, head.revision, 0, source, 0)).unwrap();
        view.core.display = Some(([3, 6], 0, 1));
        give(&mut view, frag(&wire, head.revision, 0, source, offset)).unwrap();
        assert_eq!(view.core.body, old);
        assert!(view.page.is_none());
    }

    fn older_scan_metadata() -> [Recorded; 2] {
        [
            Recorded::Settings(RecordedSettings {
                name: None,
                profile: "test".into(),
                effort: None,
            }),
            Recorded::Started { at_ms: 1 },
        ]
    }
    #[test]
    fn browser_completed_invisible_prefix_removes_repeated_older_queries() {
        let [settings, started] = older_scan_metadata();
        let records = [settings, started, wired(Role::User, "FIRST PROMPT")];
        let head = head(9000, 3, [7, 11]);
        let source = Source::default();
        // The window begins at the prompt: its invisible prefix is older.
        let latest = lh_core::Head {
            first: 2,
            ..head.clone()
        };
        let mut page = seeded(0, &latest, &[(&records[2], source)]);
        let seam = page.core.origin().unwrap();
        assert_eq!(seam.position(), (2, 0, 0));
        assert_eq!(older(&mut page).unwrap().0, 3);
        begin(&mut page, &head, false);
        for (index, record) in records.iter().enumerate() {
            assert!(!page.core.exhausted);
            assert_eq!(older(&mut page).unwrap().0, 3);
            give(
                &mut page,
                frag(record, head.revision, index as u64, source, 0),
            )
            .unwrap();
        }
        assert!(page.page.is_none());
        assert_eq!(page.core.origin(), Some(seam));
        assert_eq!(page.core.window()[0].text(), "FIRST PROMPT");
        for _ in 0..3 {
            assert!(page.core.exhausted);
            assert!(older(&mut page).is_none());
        }
    }
    #[test]
    fn browser_empty_interior_keeps_the_next_earlier_visible_source_available() {
        let [settings, started] = older_scan_metadata();
        let prompt = |text| wired(Role::User, text);
        let records = [
            prompt("EARLIER PROMPT"),
            settings,
            started,
            prompt("FIRST PROMPT"),
        ];
        let latest = lh_core::Head {
            first: 3,
            ..head(9000, 4, [7, 11])
        };
        let source = Source::default();
        let mut page = seeded(0, &latest, &[(&records[3], source)]);
        let seam = page.core.origin().unwrap();
        assert_eq!(older(&mut page).unwrap().0, 4);
        let interior = lh_core::Head {
            first: 1,
            ..latest.clone()
        };
        begin(&mut page, &interior, false);
        for (index, record) in records.iter().enumerate().skip(1) {
            give(
                &mut page,
                frag(record, interior.revision, index as u64, source, 0),
            )
            .unwrap();
        }
        assert_eq!(page.core.origin(), Some(seam));
        assert!(!page.core.exhausted);
        assert_eq!(older(&mut page).unwrap().0, 1);
        let preceding = lh_core::Head {
            first: 0,
            records: 1,
            ..latest
        };
        begin(&mut page, &preceding, false);
        give(
            &mut page,
            frag(&records[0], preceding.revision, 0, source, 0),
        )
        .unwrap();
        assert_eq!(page.core.origin().unwrap().position(), (0, 0, 0));
        let texts: Vec<_> = page.core.window().iter().map(Row::text).collect();
        assert_eq!(texts, ["EARLIER PROMPT", "FIRST PROMPT"]);
        assert!(older(&mut page).is_none());
    }

    fn older(page: &mut View) -> Option<(u64, Option<projection::LiveSource>)> {
        let at = page.core.origin();
        page.doc().older.then(|| {
            let at = at.unwrap();
            (page.core.before_index(at), page.core.live_before_source(at))
        })
    }
    fn newer(page: &mut View) -> Option<Option<projection::LiveSource>> {
        let at = page.core.newer_origin();
        page.doc()
            .newer
            .then(|| page.core.live_refill_source(at.unwrap(), true))
    }
    fn provisional_readback(table: bool) -> (View, LiveLine) {
        let head = head(101, 1, [7, 9]);
        let prompt = Recorded::from_record(&Record::Message {
            input: None,
            message: Message::text(Role::User, "literal prompt".into()),
        });
        let mut page = seeded(4096, &head, &[(&prompt.unwrap(), src(0, 101, 0))]);
        let literal = "é中 ".repeat(12_000);
        let content = if table {
            format!("| header | tail |\n| --- | --- |\n| {literal} | right |\n")
        } else {
            literal
        };
        let line = delta(101, content);
        follow(&mut page, &line);
        assert_eq!(page.core.origin().unwrap().index, u64::MAX);
        let live = older(&mut page).unwrap().1;
        assert!(live.is_some(), "an evicted provisional prefix");
        page.core.prompt.set("draft é中 kept".into());
        page.core.prompt.cursor = 8;
        (page, line)
    }
    fn readback_parts(page: &View, line: &LiveLine) -> (projection::LiveSource, [Fragment; 2]) {
        let source = page.core.live_source().unwrap();
        let span = src(0, source.through, source.run);
        let first = frag(line, source.revision, 0, span, 0);
        let last = frag(line, source.revision, 0, span, first.next.unwrap());
        assert!(last.next.is_none());
        (source, [first, last])
    }
    fn assert_draft_kept(page: &View) {
        assert_eq!(page.core.prompt.text, "draft é中 kept");
        assert_eq!(page.core.prompt.cursor, 8);
    }

    #[test]
    fn frozen_canonical_or_drop_rejects_an_issued_fragment_and_readback_descriptors() {
        for table in [false, true] {
            for canonical in [false, true] {
                let (mut page, line) = provisional_readback(table);
                // Both responses have already been validated by the owner.
                let (source, [first, last]) = readback_parts(&page, &line);
                assert_eq!(older(&mut page).unwrap().1, Some(source));
                assert!(page.page(false, true).unwrap());
                give(&mut page, first).unwrap();
                assert_eq!(older(&mut page).unwrap().1, Some(source));
                assert_eq!(newer(&mut page), Some(Some(source)));
                page.frame();
                page.local.back(3);
                page.frame();
                assert!(
                    page.local.scroll > 0,
                    "fixture must exercise a scrolled viewport"
                );
                let viewport = (page.local.scroll, page.local.anchor);
                let rows = page.core.body.clone();
                let first_id = page.core.window_first;
                if canonical {
                    page.apply(text(wired(Role::Assistant, "canonical replacement"), 202));
                } else {
                    let live = Live::State {
                        name: Phase::Dropping,
                    };
                    let dropped = LiveLine { at: 101, live };
                    let length = serde_json::to_vec(&dropped).unwrap().len() as u64;
                    let start = source.through;
                    let end = start + length + 1;
                    let position = LivePosition { run: 3, start, end };
                    let live = dropped.live;
                    page.apply(AuthorityEvent::Live {
                        at: 101,
                        position,
                        live,
                    });
                }
                assert_eq!(page.core.live_source(), None);
                assert_eq!(page.core.body, rows);
                let doc = page.doc();
                assert!(doc.detached);
                assert!(!doc.older && !doc.newer);
                let _ = give(&mut page, last);
                assert!(page.page.is_none());
                assert_eq!(page.core.body, rows, "late response adopted obsolete rows");
                assert_eq!(page.core.window_first, first_id);
                page.frame();
                assert_eq!((page.local.scroll, page.local.anchor), viewport);
                assert_draft_kept(&page);
            }
        }
    }

    #[test]
    fn active_frozen_source_still_accepts_the_complete_issued_refill() {
        for table in [false, true] {
            let (mut page, line) = provisional_readback(table);
            let seam = page.core.origin().unwrap();
            let (source, [first, last]) = readback_parts(&page, &line);
            assert_eq!(older(&mut page).unwrap().1, Some(source));
            assert!(page.page(false, true).unwrap());
            give(&mut page, first).unwrap();
            assert_eq!(older(&mut page).unwrap().1, Some(source));
            give(&mut page, last).unwrap();
            assert!(page.page.is_none());
            assert!(page.core.origin().unwrap().position() < seam.position());
            assert_eq!(page.core.live_source(), Some(source));
            assert!(page.core.body_bytes <= 4096);
            assert_draft_kept(&page);
        }
    }

    #[test]
    fn invalidated_canonical_to_live_bridge_offers_no_stale_forward_descriptor() {
        let (mut page, line) = provisional_readback(false);
        let source = page.core.live_source().unwrap();
        page.core.window = 1024;
        prepend_canonical(&mut page, "é".repeat(512));
        let seam = page.core.newer_origin().unwrap();
        assert_eq!(seam.position(), (0, 1, 0));
        // A canonical seam offers its canonical interval; live text follows
        // only from the replay that completed it empty.
        assert_eq!(newer(&mut page), Some(None));
        // The bridge an empty canonical page starts cannot adopt once
        // its live source is dropped.
        page.page = Some(page.core.live_refill_begin(seam, true).unwrap());
        let rows = page.core.body.clone();
        page.core.update(Event::Dropped, page.now);
        assert_eq!(page.core.body, rows);
        let span = src(0, source.through, source.run);
        while let Some(Read::Live { offset, .. }) = page.need() {
            if give(&mut page, frag(&line, source.revision, 0, span, offset)).is_err() {
                break;
            }
        }
        assert!(page.page.is_none());
        assert_eq!(page.core.body, rows);
        assert!(newer(&mut page).is_none_or(|live| live.is_none()));
        assert_draft_kept(&page);
    }

    #[test]
    fn browser_forward_crosses_canonical_to_live_at_the_first_byte_not_the_latest_tail() {
        let canonical = "é".repeat(512);
        let record = Record::Message {
            input: None,
            message: Message::text(Role::User, canonical.clone()),
        };
        let wire = Recorded::from_record(&record).unwrap();
        let head = head(73, 1, [3, 5]);
        let mut page = seeded(1024, &head, &[(&wire, Source::default())]);
        let text = "LIVE é中 ".repeat(1000);
        let line = delta(73, text.clone());
        let end = follow(&mut page, &line);
        let source = page.core.live_source().unwrap();
        prepend_canonical(&mut page, canonical);
        let seam = page.core.newer_origin().unwrap();
        assert_eq!(seam.position(), (0, 1, 0));
        begin(&mut page, &head, true);
        give(
            &mut page,
            frag(&wire, head.revision, 0, Source::default(), 0),
        )
        .unwrap();
        assert!(matches!(
            page.need(),
            Some(Read::Live { source: asked, .. }) if asked == source
        ));
        give(
            &mut page,
            frag(&line, source.revision, 0, src(0, end, 3), 0),
        )
        .unwrap();
        let held: String = page.core.body.iter().map(Row::text).collect();
        assert!(
            held.starts_with("LIVE é中 "),
            "the first missing live byte is restored"
        );
        assert!(text.starts_with(&held));
        assert!(page.core.body_bytes <= 1024);
        let doc = serde_json::to_value(page.doc()).unwrap();
        assert_eq!(doc["newer"], true);
        assert_eq!(page.core.newer_origin().unwrap().index, u64::MAX);
    }

    #[test]
    fn a_done_ends_a_local_turn_that_was_not_following() {
        let mut view = view();
        view.busy = true;
        view.core.activity = Some("generating");
        view.core.since = Some(Moment::default());
        view.core.following = false;
        view.apply(done());
        assert_eq!(view.core.activity, None);
        assert_eq!(view.core.since, None);
        assert!(!view.busy);
        assert!(!view.title().contains("running"), "{}", view.title());
    }

    #[test]
    fn a_page_gets_the_rgb_colours_and_the_accent_its_session_picks() {
        let colors: lh_core::color::Colors = serde_json::from_value(serde_json::json!({
            "foreground": "#eeeeee",
            "secondary": 8,
            "accent": ["#7fb3ff", "#ff7f7f", 3],
        }))
        .unwrap();
        for id in ["one", "two", "three", "four"] {
            let page = page_colors(&colors, id).unwrap();
            assert_eq!(page["foreground"], "#eeeeee");
            assert!(!page.contains_key("secondary") && !page.contains_key("background"));
            let accent = colors.accent.pick(id).hex();
            assert_eq!(page.get("accent").cloned(), accent, "{id}");
        }
        assert_eq!(page_colors(&lh_core::color::Colors::default(), "one"), None);
        let back = serde_json::from_value(serde_json::to_value(&colors).unwrap()).unwrap();
        assert_eq!(colors, back);
    }

    fn program() -> Program {
        Program {
            name: std::borrow::Cow::Borrowed("lh"),
            title: std::borrow::Cow::Borrowed("lever harness"),
            version: std::borrow::Cow::Borrowed("0.0.0"),
        }
    }
    fn sized(meta: Meta, program: Program, width: u16, height: u16) -> View {
        let env = Env {
            meta,
            window: None,
            ..Default::default()
        };
        View::new(env, program, Size { width, height })
    }
    fn view() -> View {
        let meta = Meta {
            id: "abcd1234".into(),
            name: Some("parser".into()),
            shell: "bash -c".into(),
            ..Meta::default()
        };
        sized(meta, program(), 40, 10)
    }
    fn snapshot() -> Snapshot {
        Snapshot {
            status: None,
            incarnation: "inc-7".into(),
            run: Some(4),
            seen: 0,
            busy: false,
            cursor: Default::default(),
            head: Default::default(),
        }
    }
    fn text(record: Recorded, at: u64) -> AuthorityEvent {
        AuthorityEvent::Recorded { at, record }
    }
    fn said(role: Role, content: &str, at: u64) -> AuthorityEvent {
        text(wired(role, content), at)
    }
    fn user(content: &str) -> AuthorityEvent {
        said(Role::User, content, 1)
    }
    fn started() -> AuthorityEvent {
        text(Recorded::Started { at_ms: 0 }, 1)
    }
    fn done() -> AuthorityEvent {
        let done = Done {
            outcome: Some(Outcome::Completed),
            error: None,
            detail: None,
            timing: lh_core::status::Timing {
                ended_unix_ms: 0,
                ..lh_core::status::Timing::queued(1_500)
            },
        };
        text(Recorded::Done(done), 3)
    }
    pub(super) fn approval(
        incarnation: &str,
        run: u64,
        id: u64,
        call_id: &str,
        call: &str,
    ) -> AuthorityEvent {
        AuthorityEvent::Approval {
            incarnation: incarnation.into(),
            run,
            id,
            tool_call_id: call_id.into(),
            call: call.into(),
            why: "ask".into(),
            child: None,
        }
    }
    /// The parts of a status that tests vary; the rest are quiet.
    #[derive(Default)]
    struct Status {
        incarnation: &'static str,
        run: Option<u64>,
        busy: bool,
        warming: lh_core::warming::Status,
        warnings: Vec<Notice>,
        returned: Vec<Returned>,
        log_failed: bool,
    }
    impl Status {
        fn event(self) -> AuthorityEvent {
            AuthorityEvent::Status {
                status: None,
                incarnation: self.incarnation.into(),
                end: Some(0),
                run: self.run,
                busy: self.busy,
                warming: self.warming,
                failure: None,
                warnings: self.warnings,
                queued: Vec::new(),
                returned: self.returned,
                log_failed: self.log_failed,
            }
        }
    }
    fn warning(seq: u64, text: impl Into<String>) -> Vec<Notice> {
        let text = text.into();
        vec![Notice {
            seq,
            level: Level::Warning,
            text,
        }]
    }
    fn rows(view: &mut View) -> Vec<String> {
        view.frame()
            .rows
            .iter()
            .map(|row| row_text(&row.spans))
            .collect()
    }
    fn row_text(spans: &[crate::grid::Span<'_>]) -> String {
        spans.iter().map(|span| span.text.as_ref()).collect()
    }
    fn shows(view: &mut View, needle: &str) -> bool {
        rows(view).iter().any(|row| row.contains(needle))
    }
    fn state(view: &mut View) -> serde_json::Value {
        serde_json::to_value(view.state()).unwrap()
    }

    #[test]
    fn a_stale_refill_reseeds_once_and_shows_no_error() {
        let mut block = Message::text(Role::Assistant, String::new());
        block.tool_calls.push(lh_core::conversation::Call::shell(
            "one".into(),
            serde_json::json!({"command":"printf hi"}).to_string(),
        ));
        let mut result =
            lh_core::conversation::ToolResult::new(lh_core::conversation::Status::Exited);
        result.exit_code = Some(0);
        let tool = lh_core::conversation::Message::tool("one".into(), result, "ok".into());
        let wire = |message: &Message| Recorded::Message {
            message: RecordedMessage::from(message).into_owned(),
        };
        let (block, tool, done) = (wire(&block), wire(&tool), wired(Role::Assistant, "done"));
        let records = [
            (&wired(Role::User, "go"), src(0, 1, 0)),
            (&block, src(1, 2, 1)),
            (&tool, src(2, 3, 2)),
            (&done, src(3, 4, 3)),
        ];
        let mut view = seeded(1 << 20, &head(4, 4, [0, 0]), &records);
        view.resize(Size {
            width: 60,
            height: 30,
        });
        let frame = view.frame();
        let row = (frame.rows.iter())
            .position(|line| row_text(&line.spans).starts_with(" ▸ 1 call"))
            .expect("a closed block header");
        let id = view.local.row_id(row).expect("the header is a hit");
        assert_eq!(view.core.row_click(id), crate::state::Action::Relay);
        view.relay().unwrap();
        assert!(view.detail.is_some(), "the click asks the owner");
        // Another view's edit moved the order: the rows the click named are
        // not the records their index holds any more.
        view.stale(Box::new(head(9, 1, [0, 7])), None).unwrap();
        assert_eq!(view.stale_attempts, 1, "one reseed, not a retry storm");
        assert_eq!(view.core.message, "the log changed; shown again");
        assert!(view.detail.is_none(), "a refused refill answers nothing");
        assert!(view.seed.is_some(), "the window is replaced on the head");
    }

    #[test]
    fn a_page_read_that_is_stale_reseeds_without_losing_seen() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        for event in [user("one"), said(Role::Assistant, "two", 2)] {
            view.apply(event);
        }
        assert_eq!(view.seen, 2);
        let out = view.dispatch(crate::machine::Msg::Read {
            serial: 7,
            reply: lh_core::projection::Reply::Stale(Box::new(head(9, 1, [3, 4]))),
        });
        assert!(out.is_empty(), "a refusal asks the host for nothing");
        assert!(view.seed.is_some(), "the window is replaced on the head");
        assert!(
            shows(&mut view, "one"),
            "the shown window stands until it lands"
        );
        assert_eq!(view.seen, 2, "and it still ends where it did");
        // The head lands: its one record folds, and the window is the new one.
        let fragment = frag(&wired(Role::User, "kept"), [3, 4], 0, src(0, 1, 0), 0);
        view.apply(AuthorityEvent::Projection { fragment });
        assert_eq!(view.seen, 9, "a streamed reseed never moves seen backwards");
        assert!(shows(&mut view, "kept"));
        assert!(
            !shows(&mut view, "one"),
            "the replaced window is gone whole"
        );
        assert!(
            !view.core.message.contains("Projection"),
            "{}",
            view.core.message
        );
    }

    #[test]
    fn a_reset_of_the_running_turn_keeps_its_clock_but_a_new_run_starts_it() {
        // Another view's edit reaches a page as a reset of the window. The
        // turn it shows is the same run, so its clock must not start over.
        let mut view = view();
        let mut busy = snapshot();
        busy.busy = true;
        busy.run = Some(4);
        view.apply(AuthorityEvent::Snapshot(busy.clone()));
        assert_eq!(
            view.core.since,
            Some(view.now),
            "the turn is timed from now"
        );
        view.tick(9_000);
        view.apply(AuthorityEvent::Reset {
            snapshot: busy.clone(),
        });
        assert_eq!(
            view.core.since.map(|at| at.millis()),
            Some(0),
            "the same run keeps the moment it was timed from"
        );
        // A turn that began elsewhere is timed from this view's opening, as
        // the first view of it always was.
        let mut other = busy.clone();
        other.run = Some(5);
        view.apply(AuthorityEvent::Reset { snapshot: other });
        assert_eq!(view.core.since.map(|at| at.millis()), Some(9_000));
        // Another authority may reuse the run id: its turn is not this one's.
        let mut replaced = busy.clone();
        replaced.incarnation = "inc-8".into();
        view.apply(AuthorityEvent::Reset { snapshot: replaced });
        assert_eq!(
            view.core.since.map(|at| at.millis()),
            Some(9_000),
            "a run id is not unique across authorities"
        );
        // Nor is a run id this view was told about, then told another of.
        assert_eq!(view.core.since.map(|at| at.millis()), Some(9_000));
        view.apply(AuthorityEvent::Control {
            incarnation: "inc-8".into(),
            run: Some(6),
            seen: 0,
        });
        assert_eq!(
            view.core.since, None,
            "another run is timed from its first word"
        );
    }

    #[test]
    fn a_finished_turn_leaves_no_clock_for_a_later_word_on_its_run() {
        let mut view = view();
        let mut busy = snapshot();
        busy.busy = true;
        busy.run = Some(4);
        view.apply(AuthorityEvent::Snapshot(busy.clone()));
        assert_eq!(view.core.since, Some(view.now));
        view.tick(9_000);
        view.apply(done());
        assert_eq!(view.core.since, None, "the turn it timed is over");
        view.apply(AuthorityEvent::Reset { snapshot: busy });
        assert_eq!(
            view.core.since.map(|at| at.millis()),
            Some(9_000),
            "a later word on that run is timed from when it is heard"
        );
    }

    #[test]
    fn a_reseed_during_a_run_is_repaired_by_the_next_follow_read_of_its_lines() {
        // A turn is running: its prompt is a record, the reply so far is the
        // run's own lines. Another view's edit replaces the window, and a head
        // holds no line, so the rows come back from the next follow read of the
        // run instead of the read whose captured order the reseed replaced.
        let prompt = wired(Role::User, "go");
        let opened = head(3, 1, [7, 0]);
        let mut page = seeded(1 << 20, &opened, &[(&prompt, src(0, 3, 0))]);
        page.apply(started());
        let said = delta(3, "thinking aloud".into());
        follow(&mut page, &said);
        assert!(shows(&mut page, "thinking aloud"));
        // The owner refuses the window: the head that supersedes it starts the
        // seed again, and no row of the old order survives it.
        page.stale(Box::new(head(9, 1, [7, 4])), Some(true))
            .unwrap();
        page.apply(AuthorityEvent::Projection {
            fragment: frag(&prompt, [7, 4], 0, src(0, 4, 0), 0),
        });
        assert!(page.seed.is_none(), "the reseed landed");
        assert_eq!(page.core.display.map(|at| at.0), Some([7, 4]));
        assert!(
            !shows(&mut page, "thinking aloud"),
            "a head carries records, never a run's lines"
        );
        // One follow read of the run from its start: the whole row is back,
        // once, and no prefix of the replaced window is left over.
        follow(&mut page, &said);
        let rows = rows(&mut page).join("\n");
        assert_eq!(rows.matches("thinking aloud").count(), 1, "{rows}");
        assert!(
            !page.core.message.contains("Projection"),
            "{}",
            page.core.message
        );
    }

    #[test]
    fn a_fault_from_a_read_is_shown_while_a_refusal_is_not() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        view.apply(user("one"));
        let out = view.dispatch(crate::machine::Msg::Read {
            serial: 3,
            reply: lh_core::projection::Reply::Stale(Box::new(head(9, 1, [3, 4]))),
        });
        assert!(out.is_empty());
        assert_eq!(view.core.message, "the log changed; shown again");
        // The same funnel must not swallow a fault: a protocol error is not the
        // owner saying this window moved, and the user has to see it.
        let _ = view.dispatch(crate::machine::Msg::HostError {
            error: "RuntimeProtocol".into(),
        });
        assert_eq!(view.core.message, "RuntimeProtocol", "a fault is shown");
    }

    #[test]
    fn a_third_stale_in_one_action_notes_and_stops() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        view.apply(user("kept prompt"));
        let fresh = head(9, 2, [4, 5]);
        for attempt in 0..3 {
            view.stale(Box::new(fresh.clone()), None).unwrap();
            assert_eq!(view.stale_attempts, attempt + 1);
        }
        assert!(view.seed.is_some(), "the last reseed is still in flight");
        // A fourth in the same action stops: nothing more is asked of a log
        // that keeps changing, and nothing failed.
        view.stale(Box::new(fresh), None).unwrap();
        assert!(view.seed.is_none() && view.page.is_none() && view.detail.is_none());
        assert!(
            rows(&mut view)
                .iter()
                .any(|row| row.contains("the log keeps changing")),
            "one note says why"
        );
        assert!(
            shows(&mut view, "kept prompt"),
            "the window shown stays whole"
        );
        assert!(
            !view.core.message.contains("Projection"),
            "{}",
            view.core.message
        );
    }

    #[test]
    fn a_turn_shows_its_prompt_its_reply_and_its_end() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        for event in [user("hello"), said(Role::Assistant, "hi there", 2), done()] {
            view.apply(event);
        }
        let shown = rows(&mut view);
        let at = |needle: &str| {
            let found = shown.iter().position(|row| row.contains(needle));
            found.unwrap_or_else(|| panic!("{needle} is not on screen: {shown:?}"))
        };
        assert!(at("hello") < at("hi there"), "the reply follows the prompt");
        assert!(at("hi there") < at("1.5s"), "the turn ends under its reply");
        assert_eq!(view.seen, 3, "the last record's offset is the boundary");
    }

    #[test]
    fn document_reseeds_keep_rewind_and_admission_ids_but_no_other_surface_effects() {
        use crate::machine::Pending;
        for reset in [false, true] {
            let mut view = view();
            view.apply(AuthorityEvent::Snapshot(snapshot()));
            view.resize(Size {
                width: 80,
                height: 24,
            });
            view.apply(approval("inc-7", 4, 7, "literal-call", "printf literal"));
            view.frame();
            view.presented(view.presentation());
            assert!(view.consent());
            let pick = Pending::Pick {
                base: "literal".into(),
                cursor: 7,
                start: 0,
                revision: 0,
            };
            for (id, pending) in [
                Pending::Submit("original admission".into()),
                Pending::Rewind,
                Pending::Command,
                Pending::Answer(4, 7),
                Pending::Cancel,
                Pending::SendNow,
                Pending::Pager,
                Pending::Snippet,
                pick,
            ]
            .into_iter()
            .enumerate()
            {
                view.pending.insert(id as u64 + 1, pending);
            }
            view.apply(if reset {
                AuthorityEvent::Reset {
                    snapshot: snapshot(),
                }
            } else {
                AuthorityEvent::Snapshot(snapshot())
            });
            assert_eq!(view.pending.keys().copied().collect::<Vec<_>>(), [1, 2]);
            assert!(!view.consent(), "reseeding does not preserve paint consent");
            let mut next = snapshot();
            next.incarnation = "different-authority".into();
            view.apply(AuthorityEvent::Snapshot(next));
            assert!(
                view.pending.is_empty(),
                "authority changes fence both kinds"
            );
        }
    }

    fn reload() -> (Snapshot, Vec<Fragment>) {
        let mut next = snapshot();
        next.head = head(40, 2, [3, 5]);
        let parts = ["new one", "new two"]
            .iter()
            .zip(0..)
            .map(|(content, index)| {
                let AuthorityEvent::Recorded { record, .. } = user(content) else {
                    unreachable!()
                };
                frag(&record, [3, 5], index, Default::default(), 0)
            })
            .collect();
        (next, parts)
    }
    fn project(view: &mut View, fragment: &Fragment) {
        let fragment = fragment.clone();
        view.apply(AuthorityEvent::Projection { fragment });
    }

    #[test]
    fn a_reload_that_fails_partway_keeps_the_window_shown_and_reports() {
        // A page host streams the reload; a refused fragment keeps its seam.
        let mut page = view();
        page.apply(AuthorityEvent::Snapshot(snapshot()));
        page.apply(user("old prompt"));
        let (next, parts) = reload();
        page.apply(AuthorityEvent::Snapshot(next));
        project(&mut page, &parts[0]);
        let mut bad = parts[1].clone();
        bad.revision[0] ^= 1;
        project(&mut page, &bad);
        assert_eq!(
            page.core.message, "ProjectionFragment",
            "the failure is told"
        );
        assert!(
            shows(&mut page, "old prompt"),
            "the shown window stays whole"
        );
        assert!(!shows(&mut page, "new one"));
        project(&mut page, &parts[1]);
        assert!(!shows(&mut page, "old prompt"));
        assert!(shows(&mut page, "new two"));
        // A native host reads the same reload; a failed read ends it unadopted.
        let mut native = view();
        native.apply(user("old prompt"));
        let (next, parts) = reload();
        native.reseed(next.head, Some(false), None).unwrap();
        assert!(matches!(native.need(), Some(Read::Record { index: 0, .. })));
        give(&mut native, parts[0].clone()).unwrap();
        native.read_failed(None);
        assert!(native.need().is_none() && native.seed.is_none());
        assert!(shows(&mut native, "old prompt"));
    }

    #[test]
    fn a_reload_keeps_the_terminals_state_in_both_hosts() {
        for native in [false, true] {
            let mut view = view();
            view.apply(AuthorityEvent::Snapshot(snapshot()));
            view.apply(user("old prompt"));
            view.apply(approval("inc-7", 4, 7, "call", "printf kept"));
            view.core.prompt.set("draft".into());
            view.core.message = "kept message".into();
            view.core.queued("queued prompt");
            view.local.scroll = 3;
            let (next, parts) = reload();
            if native {
                view.reseed(next.head, Some(false), None).unwrap();
                while let Some(Read::Record { index, .. }) = view.need() {
                    give(&mut view, parts[index as usize].clone()).unwrap();
                }
            } else {
                view.apply(AuthorityEvent::Snapshot(next));
                for fragment in &parts {
                    project(&mut view, fragment);
                }
            }
            assert!(view.seed.is_none(), "native {native}");
            let shown: Vec<_> = view.core.body.iter().map(Row::text).collect();
            assert!(shown.iter().any(|row| row.contains("new two")), "{shown:?}");
            assert!(!shown.iter().any(|row| row.contains("old prompt")));
            assert_eq!(view.core.prompt.text, "draft");
            assert_eq!(view.core.message, "kept message");
            assert_eq!(view.core.pending, ["queued prompt"]);
            // A native host tells its questions' changes; a stream announces
            // the open ones again after the swap.
            assert_eq!(view.core.asking.len(), usize::from(native));
            assert_eq!(
                view.local.scroll, 0,
                "the viewport returns to the newest row"
            );
            assert_eq!(view.seen, 40);
        }
    }

    #[test]
    fn a_streamed_reload_runs_as_the_view_does_when_it_swaps_in() {
        for busy in [false, true] {
            let mut view = view();
            view.apply(AuthorityEvent::Snapshot(snapshot()));
            let (mut next, parts) = reload();
            next.busy = !busy;
            view.apply(AuthorityEvent::Snapshot(next));
            project(&mut view, &parts[0]);
            // The run changes mid-reload: the swap takes the newer word.
            let status = Status {
                incarnation: "inc-7",
                run: Some(4),
                busy,
                ..Status::default()
            };
            view.apply(status.event());
            project(&mut view, &parts[1]);
            assert!(view.seed.is_none());
            assert_eq!(view.core.following, busy, "busy {busy}");
            assert_eq!(view.core.since.is_some(), busy, "busy {busy}");
        }
    }

    #[test]
    fn a_streamed_reload_shows_exactly_the_questions_announced_after_it() {
        let ask = |id: u64| {
            approval(
                "inc-7",
                4,
                id,
                &format!("call-{id}"),
                &format!("printf {id}"),
            )
        };
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        view.apply(ask(7));
        let (next, parts) = reload();
        view.apply(AuthorityEvent::Snapshot(next));
        for fragment in &parts {
            project(&mut view, fragment);
        }
        assert!(view.core.asking.is_empty(), "no stale question survives");
        view.apply(ask(8));
        let open: Vec<_> = view.core.asking.iter().map(|a| a.question.id).collect();
        assert_eq!(open, [8]);
    }

    #[test]
    fn a_snapshot_names_the_authority_and_a_reset_starts_again() {
        let mut view = view();
        view.apply(user("hello"));
        assert!(shows(&mut view, "hello"));
        view.apply(AuthorityEvent::Reset {
            snapshot: snapshot(),
        });
        let state = state(&mut view);
        assert_eq!(state["identity"]["incarnation"], "inc-7");
        assert_eq!(state["identity"]["run"], 4);
        assert_eq!(state["identity"]["seen"], 0);
        assert!(!shows(&mut view, "hello"));
    }

    #[test]
    fn a_document_poll_carries_what_follows_the_last_one() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        view.apply(user("hello"));
        let first = serde_json::to_value(view.doc()).unwrap();
        assert_eq!(first["schema"], 2);
        let rows = first["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{first}");
        assert_eq!(rows[0]["kind"], "user");
        assert_eq!(rows[0]["space"], "user");
        assert!(first["window_first"].is_number());
        let second = serde_json::to_value(view.doc()).unwrap();
        assert!(second["rows"].as_array().unwrap().is_empty(), "{second}");
        assert_eq!(second["gen"], first["gen"], "no rebuild between polls");
        view.apply(AuthorityEvent::Reset {
            snapshot: snapshot(),
        });
        let rebuilt = serde_json::to_value(view.doc()).unwrap();
        assert_ne!(rebuilt["gen"], first["gen"]);
    }

    fn live(kind: Chunk, content: String, elapsed_ms: u64) -> AuthorityEvent {
        let live = Live::Delta {
            kind,
            content,
            elapsed_ms: Some(elapsed_ms),
        };
        let position = Default::default();
        AuthorityEvent::Live {
            at: 2,
            position,
            live,
        }
    }

    #[test]
    fn live_utf8_uses_lossless_source_pieces_in_the_same_row_window() {
        let mut view = view();
        view.apply(started());
        let content = "é".repeat(65_536);
        view.apply(live(Chunk::Text, content.clone(), 10));
        let doc = serde_json::to_value(view.doc()).unwrap();
        let rows = doc["rows"].as_array().unwrap().iter();
        let runs = rows.filter_map(|row| row["runs"].as_array()).flatten();
        let text: String = runs.filter_map(|run| run["t"].as_str()).collect();
        assert_eq!(text, content);
        assert!(view.core.body_bytes <= view.core.budget());
        assert!(doc["live"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_reasoning_delta_shows_as_activity_and_no_row() {
        let mut view = view();
        view.apply(started());
        // The wire redacts the text; a view handed one anyway still shows no
        // row of it, because the fold reads only its presence.
        view.apply(live(Chunk::Reasoning, "synthetic-secret".into(), 20));
        let shown = rows(&mut view);
        let working = shown.iter().any(|row| row.contains("working"));
        assert!(working, "the activity word names the turn: {shown:?}");
        let leaked = shown.join("\n").contains("synthetic-secret");
        assert!(!leaked, "no reasoning text reaches a row: {shown:?}");
    }
    #[test]
    fn the_clock_is_the_one_a_tick_gave() {
        let mut view = view();
        view.apply(started());
        let early = rows(&mut view).join("\n");
        view.tick(75_000);
        let late = rows(&mut view).join("\n");
        assert!(early.contains("working"), "{early}");
        assert!(late.contains("1m15s"), "{late}");
        assert_eq!(late.matches("working").count(), 1);
    }

    #[test]
    fn a_resize_wraps_again_at_the_new_width() {
        let mut view = view();
        view.apply(user(
            "a prompt long enough to wrap several times across forty columns",
        ));
        let size = |width, height| Size { width, height };
        assert_eq!(view.frame().size, size(40, 10));
        view.resize(size(20, 10));
        let scene = view.frame();
        assert_eq!(scene.size.width, 20);
        assert!(
            scene
                .rows
                .iter()
                .all(|row| row_text(&row.spans).chars().count() <= 20)
        );
    }

    #[test]
    fn the_authoritys_meta_renames_the_session_and_sets_auto() {
        let mut view = view();
        let facts = Meta {
            name: Some("renamed".into()),
            head: "profile model".into(),
            ..Meta::default()
        };
        view.apply(AuthorityEvent::Meta { facts, auto: true });
        assert_eq!(view.core.meta.name.as_deref(), Some("renamed"));
        assert_eq!(view.core.meta.head, "profile model");
        assert!(view.core.meta.auto, "the authority's own flag crosses");
        let state = state(&mut view);
        assert_eq!(state["session"]["name"], "renamed");
        assert_eq!(state["session"]["auto"], true);
        view.apply(AuthorityEvent::Meta {
            facts: Meta::default(),
            auto: false,
        });
        assert_eq!(view.core.meta.name, None);
        assert!(!view.core.meta.auto);
    }

    fn usage(prompt: u64, completion: u64) -> Usage {
        Usage::parse(&serde_json::json!({
            "prompt_tokens": prompt, "completion_tokens": completion, "cost": 0.25,
        }))
        .unwrap()
    }

    #[test]
    fn a_snapshot_head_carries_the_whole_logs_totals_and_later_warms_add_to_them() {
        use lh_core::{record::Warm, warming};
        let warm = Warm {
            at_ms: 20,
            phase: warming::Phase::Idle,
            source: 10,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(usage(100, 1)),
                ..Attempt::default()
            },
        };
        let totals = |count: usize| {
            let mut total = UsageTotal::default();
            for _ in 0..count {
                warm.count(&mut total);
            }
            total
        };
        // The bounded tail holds one of the six warms the whole log does.
        let mut seeded = snapshot();
        seeded.head = lh_core::Head {
            end: 10,
            warming: totals(6),
            warm_requests: 6,
            first: 3,
            records: 4,
            ..lh_core::Head::default()
        };
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(seeded));
        let wire = Recorded::Warm(warm.clone());
        project(&mut view, &frag(&wire, [0, 0], 3, Source::default(), 0));
        assert_eq!(view.core.warming_usage, totals(6));
        assert_eq!(view.core.warm_requests, 6);
        view.apply(text(wire, 20));
        let inference = view.core.usage.clone();
        let warming = warming::Status {
            state: warming::State::Scheduled,
            reason: Some("idle window".into()),
            next_at_ms: Some(1_000),
            decision: None,
        };
        for _ in 0..2 {
            let status = Status {
                incarnation: "inc-7",
                warming: warming.clone(),
                ..Status::default()
            };
            view.apply(status.event());
            assert_eq!(view.core.warming_usage, totals(7));
            assert_eq!(view.core.warm_requests, 7);
            assert_eq!(view.core.usage, inference);
            assert_eq!(view.core.warming, warming);
            let state = state(&mut view);
            let mut tokens = state["status"].as_array().unwrap().iter();
            assert!(tokens.any(|token| token["text"] == "cache warm scheduled"));
        }
    }

    fn projected(turn: UsageTotal, total: UsageTotal, cost: bool) -> (View, crate::Ui) {
        let mut v = view();
        v.core.meta.cost = cost;
        v.core.turn = turn;
        v.core.usage = total;
        let state = v.state();
        (v, state)
    }
    fn assert_usage(state: &crate::Ui, turn: Option<u64>, total: Option<u64>, label: &str) {
        assert_eq!((state.usage.turn, state.usage.total), (turn, total));
        assert_eq!(state.usage.label, label);
        let wire = serde_json::to_value(state).unwrap();
        assert_eq!(wire["usage"]["turn"], serde_json::json!(turn));
        assert_eq!(wire["usage"]["total"], serde_json::json!(total));
    }

    #[test]
    fn projected_combined_usage_is_null_and_unknown_on_overflow() {
        let max = "18446744073709551615/18446744073709551615";
        for (prompt, completion, expected, label) in [
            (0, 0, Some(0), "0/0"),
            (u64::MAX, 0, Some(u64::MAX), max),
            (u64::MAX, 1, None, "unknown/unknown"),
            (1, u64::MAX, None, "unknown/unknown"),
            (u64::MAX, u64::MAX, None, "unknown/unknown"),
        ] {
            let turn = UsageTotal {
                prompt,
                completion,
                ..UsageTotal::default()
            };
            let (_, state) = projected(turn.clone(), turn, false);
            assert_usage(&state, expected, expected, label);
        }
        let turn = UsageTotal {
            prompt: u64::MAX,
            completion: 1,
            ..UsageTotal::default()
        };
        let total = UsageTotal {
            prompt: 3,
            completion: 4,
            ..UsageTotal::default()
        };
        let (_, state) = projected(turn, total, false);
        assert_usage(&state, None, Some(7), "unknown/7");
    }

    #[test]
    fn a_failed_attempt_without_usage_renders_unknown() {
        let attempt: lh_core::wire::RecordedAttempt = serde_json::from_value(serde_json::json!({
            "attempt": 1,
            "http_status": 0,
            "error": "ConnectFailed",
            "bytes": 0,
            "ms": 1,
            "retry_ms": null,
            "output_ms": null,
            "answer_ms": null,
            "usage": null,
            "timings": null,
            "cost_usd_estimate": null
        }))
        .unwrap();
        let mut view = view();
        view.fold(Recorded::Attempt(attempt));
        let state = view.state();
        assert_usage(&state, None, None, "unknown/unknown");
    }

    #[test]
    fn incomplete_usage_counts_are_unknown_independently_and_keep_known_cost() {
        for output in [false, true] {
            for missing in [false, true] {
                let mut incomplete = UsageTotal::default();
                let (prompt, completion) = if output { (0, u64::MAX) } else { (u64::MAX, 0) };
                incomplete.add(Some(usage(prompt, completion)), None);
                let rest = (!missing).then(|| usage(u64::from(!output), u64::from(output)));
                incomplete.add(rest, None);
                assert!(!incomplete.complete);
                let sum = incomplete.prompt.checked_add(incomplete.completion);
                assert_eq!(sum, Some(u64::MAX));
                for turn_incomplete in [false, true] {
                    let mut exact = UsageTotal::default();
                    exact.add(Some(usage(3, 4)), None);
                    let (state, cost) = if turn_incomplete {
                        let (_, state) = projected(incomplete.clone(), exact, true);
                        assert_usage(&state, None, Some(7), "unknown/7");
                        (state, "$0.25")
                    } else {
                        let (_, state) = projected(exact, incomplete.clone(), true);
                        assert_usage(&state, Some(7), None, "7/unknown");
                        (state, if missing { "≥ $0.25" } else { "$0.50" })
                    };
                    assert!(state.status.iter().any(|token| token.text == cost));
                }
            }
        }
        let mut unknown = UsageTotal::default();
        unknown.add(None, None);
        let (_, state) = projected(unknown.clone(), unknown, false);
        assert_eq!((state.usage.turn, state.usage.total), (None, None));
        assert_eq!(state.usage.label, "unknown/unknown");
    }

    #[test]
    fn usage_projection_keeps_the_last_exact_sum_before_component_overflow() {
        for completion in [false, true] {
            let mut total = UsageTotal::default();
            for count in [u64::MAX - 1, 1] {
                let usage = if completion {
                    usage(0, count)
                } else {
                    usage(count, 0)
                };
                total.add(Some(usage), None);
            }
            assert!(total.complete);
            let (_, state) = projected(total.clone(), total, false);
            assert_eq!(
                (state.usage.turn, state.usage.total),
                (Some(u64::MAX), Some(u64::MAX))
            );
            assert_eq!(
                state.usage.label,
                "18446744073709551615/18446744073709551615"
            );
        }
    }

    #[test]
    fn a_faulted_log_keeps_its_token_until_a_status_clears_it() {
        let mut view = view();
        let status = |log_failed| {
            let status = Status {
                log_failed,
                ..Status::default()
            };
            status.event()
        };
        let shown = |view: &View| {
            (view.core.status_tokens(false, None).iter())
                .any(|token| token.text == lh_core::authority::LOG_FAILED)
        };
        assert!(!shown(&view));
        for _ in 0..2 {
            view.apply(status(true));
            assert!(shown(&view), "sticky across statuses");
        }
        view.apply(status(false));
        assert!(!shown(&view));
    }

    #[test]
    fn a_warning_shows_once_and_only_when_it_is_newer() {
        let mut view = view();
        let status = |seq: u64, text: &str| {
            let status = Status {
                warnings: warning(seq, text),
                ..Status::default()
            };
            status.event()
        };
        view.apply(status(4, "lost the stream"));
        assert_eq!(view.core.message, "lost the stream");
        view.core.message.clear();
        view.apply(status(4, "lost the stream"));
        assert_eq!(view.core.message, "");
        view.apply(status(2, "an older warning"));
        assert_eq!(view.core.message, "");
        view.apply(status(5, "a newer warning"));
        assert_eq!(view.core.message, "a newer warning");
    }

    #[test]
    fn the_draft_crosses_a_state_packet_once() {
        let mut view = view();
        view.apply(started());
        let first = state(&mut view);
        assert_eq!(
            first["prompt"]["changed"], true,
            "an empty draft is the first news"
        );
        assert_eq!(first["prompt"]["text"], "");
        let steady = state(&mut view);
        assert_eq!(steady["prompt"]["changed"], false);
        let draft = &steady["prompt"]["text"];
        assert_eq!(
            draft,
            &serde_json::Value::Null,
            "no draft rides a steady poll"
        );
        let input = crate::input::Input::Key(Key::new(Code::Char('a')));
        view.dispatch(crate::machine::Msg::Input { at_ms: 2, input });
        let typed = state(&mut view);
        assert_eq!(typed["prompt"]["changed"], true);
        assert_eq!(typed["prompt"]["text"], "a");
    }

    #[test]
    fn settings_rename_the_session_and_its_banner() {
        let mut view = view();
        view.apply(AuthorityEvent::Settings(RecordedSettings {
            name: Some("work".into()),
            profile: "fast".into(),
            effort: None,
        }));
        assert_eq!(view.core.meta.name.as_deref(), Some("work"));
        let first = rows(&mut view);
        assert!(first.iter().any(|row| row.contains("work")), "{first:?}");
    }

    #[test]
    fn an_unknown_event_is_ignored_rather_than_failing() {
        let mut view = view();
        view.apply(AuthorityEvent::Unknown(serde_json::json!({
            "type": "from_a_newer_authority",
            "content": {"secret": "synthetic-secret"}
        })));
        assert!(!state(&mut view).to_string().contains("synthetic-secret"));
        assert!(!rows(&mut view).join("\n").contains("synthetic-secret"));
    }

    #[test]
    fn a_transport_loss_names_itself_and_its_recovery() {
        let mut view = view();
        for (connected, retry_ms, refused, message) in [
            (false, Some(4_000), None, "reconnecting in 4s"),
            (true, None, None, "connected"),
            (
                false,
                None,
                Some("another client holds the run"),
                "refused: another client holds the run",
            ),
        ] {
            let refused = refused.map(Into::into);
            view.apply(AuthorityEvent::Transport {
                connected,
                retry_ms,
                refused,
            });
            assert_eq!(view.core.message, message);
            assert_eq!(view.connected, connected);
        }
    }

    #[test]
    fn returned_text_comes_back_once_however_often_a_status_says_it() {
        let mut view = view();
        let entry = Returned {
            receipt: Receipt {
                input: 0,
                client: "browser".into(),
                id: 1,
            },
            text: "not sent".into(),
            fenced: false,
            sequence: 5,
        };
        let status = |incarnation, returned, warnings| {
            let status = Status {
                incarnation,
                run: Some(2),
                busy: true,
                warnings,
                returned,
                ..Status::default()
            };
            status.event()
        };
        let returned = |incarnation| status(incarnation, vec![entry.clone()], Vec::new());
        let warned = |incarnation, seq| {
            status(
                incarnation,
                Vec::new(),
                warning(seq, format!("warning {seq}")),
            )
        };
        view.apply(returned(""));
        assert_eq!(view.core.prompt.text, "not sent");
        view.core.prompt.set(String::new());
        view.apply(returned(""));
        assert_eq!(view.core.prompt.text, "", "said once, applied once");
        // A new authority counts from the start again: its own fifth prompt
        // and its first warning are news.
        view.apply(warned("", 3));
        view.apply(AuthorityEvent::Control {
            incarnation: "inc-8".into(),
            run: Some(2),
            seen: 0,
        });
        view.apply(returned("inc-8"));
        assert_eq!(view.core.prompt.text, "not sent", "the new authority's");
        view.apply(warned("inc-8", 1));
        assert_eq!(view.core.message, "warning 1");
    }

    #[test]
    fn warnings_and_notes_count_apart_and_a_snapshot_line_shows() {
        let mut view = view();
        let notice = |level, seq: u64| {
            AuthorityEvent::Notice(Notice {
                seq,
                level,
                text: format!("{level:?} {seq}"),
            })
        };
        view.apply(notice(Level::Warning, 7));
        assert_eq!(view.core.message, "", "a notice is a row, not the status");
        view.apply(notice(Level::Detail, 1));
        view.apply(notice(Level::Detail, 1));
        view.apply(notice(Level::Detail, 0));
        view.apply(notice(Level::Warning, 3));
        let texts: Vec<String> = view.core.body.iter().map(Row::text).collect();
        let shown = |text: &str| texts.iter().filter(|row| row.contains(text)).count();
        assert_eq!(shown("Warning 7"), 1);
        assert_eq!(
            shown("Detail 1"),
            1,
            "a note under the last warning shows, once"
        );
        assert_eq!(shown("Detail 0"), 1, "a snapshot's own line shows");
        assert_eq!(shown("Warning 3"), 0, "an older warning is not news");
    }

    #[test]
    fn a_run_that_stops_without_done_leaves_no_phase() {
        let mut view = view();
        let status = |busy| {
            let status = Status {
                run: Some(2),
                busy,
                ..Status::default()
            };
            status.event()
        };
        view.apply(status(true));
        view.core.model_activity = Some(crate::state::ModelActivity::Generating);
        assert_eq!(view.core.phase_word(), Some("generating"));
        view.apply(status(false));
        assert_eq!(view.core.phase_word(), None, "no phase stays on screen");
        assert!(view.core.calls.is_empty());
    }

    #[test]
    fn the_state_is_bounded_and_names_nothing_secret() {
        let mut view = view();
        view.apply(AuthorityEvent::Control {
            incarnation: "inc-7".into(),
            run: Some(4),
            seen: 9,
        });
        let state = state(&mut view);
        assert_eq!(state["identity"]["incarnation"], "inc-7");
        assert_eq!(state["identity"]["run"], 4);
        assert_eq!(state["identity"]["seen"], 9);
        assert_eq!(state["title"], "lh \u{b7} parser");
        assert!(state["prompt"]["text"].is_string());
        assert_eq!(state["prompt"]["limit"], crate::prompt::INPUT_LIMIT);
        assert_eq!(state["session"]["program"], "lh");
        assert_eq!(state["queued"]["count"], 0);
    }

    #[test]
    fn the_banner_is_the_frames_first_row() {
        let meta = Meta {
            id: "abcd1234".into(),
            shell: "bash -c".into(),
            ..Meta::default()
        };
        let mut view = sized(meta, program(), 60, 24);
        let scene = view.frame();
        let banner: Vec<String> = (scene.rows.iter())
            .take(view.local.head_rows.len())
            .map(|row| row_text(&row.spans))
            .collect();
        let opened = banner
            .iter()
            .any(|row| row.contains("lever harness v0.0.0"));
        assert!(opened, "the banner opens the frame: {banner:?}");
    }

    pub(super) fn plain(size: Size) -> View {
        View::new(Env::default(), Program::default(), size)
    }

    #[test]
    fn return_cursor_is_constant_space_and_duplicate_old_delivery_never_restores_again() {
        let mut view = plain(Size {
            width: 40,
            height: 12,
        });
        view.adopt("one");
        for sequence in 1..=10_000 {
            view.restored(sequence, String::new());
        }
        assert_eq!(view.returned, 10_000);
        view.core.prompt.set("draft".into());
        view.restored(1, "old duplicate".into());
        assert_eq!(view.core.prompt.text, "draft");
        view.adopt("two");
        assert_eq!(view.returned, 0);
        view.restored(1, "new recipient incarnation".into());
        assert!(view.core.prompt.text.contains("new recipient incarnation"));
    }
    #[test]
    fn provisional_origins_cross_json_without_javascript_integer_rounding() {
        let origin = Origin {
            index: u64::MAX,
            row: 2,
            part: 65_536,
            source: src(19, 73, 6),
        };
        let json = serde_json::to_value(origin).unwrap();
        assert_eq!(json["index"], serde_json::Value::Null);
        assert_eq!(json["part"], 65_536);
        assert_eq!(serde_json::from_value::<Origin>(json).unwrap(), origin);
        let canonical = Origin {
            index: 17,
            ..origin
        };
        assert_eq!(serde_json::to_value(canonical).unwrap()["index"], 17);
    }

    #[test]
    fn sparse_source_cells_have_the_same_literal_shape_in_native_and_page_documents() {
        let head = lh_core::Head {
            revision: [3, 5],
            records: 1,
            total_records: 1,
            ..Default::default()
        };
        let wire = wired(
            Role::Assistant,
            format!("| a | {} | 中 |", "b".repeat(8192)),
        );
        let mut view = plain(Size {
            width: 40,
            height: 12,
        });
        view.core.window = 1024;
        view.core.seed_begin(&mut view.local, &head, &view.program);
        view.core.seed_display(
            wire.clone(),
            &head,
            0,
            Default::default(),
            Moment::default(),
        );
        view.core.seed_end(&head, None);
        let cells = |view: &mut View| -> Vec<serde_json::Value> {
            let doc = serde_json::to_value(view.doc()).unwrap();
            let rows = doc["rows"].as_array().unwrap().iter();
            rows.filter_map(|row| row["cells"].as_array())
                .flatten()
                .cloned()
                .collect()
        };
        let shown = cells(&mut view);
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0]["column"], 2);
        assert_eq!(shown[0]["offset"], 0);
        assert_eq!(shown[0]["runs"][0]["t"], "中");
        let grid: Vec<_> = crate::grid::rows(&view.core.body, 20)
            .iter()
            .map(Line::text)
            .collect();
        assert_eq!(grid, ["┌────┐", "│ 中 │", "└────┘"]);
        for _ in 0..24 {
            let seam = view.core.origin().unwrap();
            if seam.position() == (0, 0, 0) {
                break;
            }
            begin(&mut view, &head, false);
            replay_page_parts(&mut view, &wire, Default::default());
            assert!(view.core.origin().unwrap().position() < seam.position());
            assert!(view.core.body_bytes <= 1024);
        }
        assert_eq!(view.core.origin().unwrap().position(), (0, 0, 0));
        let first = cells(&mut view);
        assert_eq!(first[0]["column"], 0);
        assert_eq!(first[0]["runs"][0]["t"], "a");
        assert_eq!(first.iter().filter(|cell| cell["column"] == 0).count(), 1);
    }
}

impl std::ops::Deref for View {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}
#[cfg(test)]
impl View {
    pub(crate) fn sample() -> Self {
        Self::new(
            Env::default(),
            Program::default(),
            Size {
                width: 80,
                height: 24,
            },
        )
    }
}
impl std::ops::DerefMut for View {
    fn deref_mut(&mut self) -> &mut Core {
        &mut self.core
    }
}

#[cfg(test)]
mod panel_tests {
    use super::view_tests::{approval, plain};
    use super::*;
    use crate::line::{Line, Row, Style};
    use crate::{Cmd, Msg, TextEdit, router::Capabilities};
    use lh_core::authority::{Receipt, Returned};
    use lh_core::keys::{Code, Key};

    fn delivery() -> AuthorityEvent {
        AuthorityEvent::Delivery {
            incarnation: "literal".into(),
            recipient: "recipient".into(),
            generation: 9,
            entries: vec![Returned {
                receipt: Receipt {
                    input: 0,
                    client: "origin".into(),
                    id: 1,
                },
                text: "original\ncomplete".into(),
                fenced: false,
                sequence: 9,
            }],
        }
    }
    #[test]
    fn suffix_uses_the_old_boundary_even_when_new_ids_are_larger_or_suffix_is_empty() {
        let mut v = View::sample();
        let row = |id, text| Row::new(id, RowKind::Paragraph, Line::new(Style::Plain, text));
        // Literal window mutations exercise the projection seam, not a second fold.
        v.core.body = vec![row(10, "prefix"), row(20, "old"), row(30, "tail")].into();
        let first = v.doc();
        assert_eq!(first.first_changed, Some(10));
        let epoch = first.r#gen;
        v.core.body.splice(1..3, vec![row(40, "replacement")]);
        let patch = v.doc();
        assert_eq!(patch.first_changed, Some(20));
        assert_eq!(patch.rows.iter().map(|r| r.id).collect::<Vec<_>>(), [40]);
        assert_eq!(patch.r#gen, epoch);
        v.core.body.truncate(1);
        let deletion = v.doc();
        assert_eq!(deletion.first_changed, Some(40));
        assert!(deletion.rows.is_empty());
        assert_eq!(deletion.r#gen, epoch);
        let quiet = v.step(Msg::Tick { now_ms: 12 });
        assert!(quiet.doc.rows.is_empty());
        assert!(quiet.doc.first_changed.is_none());
        assert!(quiet.doc.live.is_none());
        v.resize(Size {
            width: 120,
            height: 30,
        });
        assert!(v.doc().rows.is_empty());
        v.core.body.retire(1);
        v.core.window_first = 50;
        let trim = v.doc();
        assert_eq!(trim.window_first, 50);
        assert!(trim.rows.is_empty());
        assert_eq!(trim.r#gen, epoch);
        v.reset();
        assert!(v.doc().r#gen > epoch);
    }
    #[test]
    fn lost_ack_reset_ime_conflict_and_late_command_cannot_lose_the_retained_original() {
        let mut v = View::sample();
        v.adopt("literal");
        v.core.prompt.set("new typing".into());
        v.core.prompt.cursor = 3;
        v.apply(delivery());
        let first = v.state();
        assert_eq!(first.delivery_ack.unwrap().generation, 9);
        assert_eq!(v.core.prompt.text, "new typing");
        assert_eq!(v.core.prompt.cursor, 3);
        v.apply(delivery());
        assert_eq!(v.recovered.len(), 1);
        v.reset();
        v.adopt("literal");
        v.apply(delivery());
        assert_eq!(v.recovered.len(), 1);
        assert_eq!(v.core.prompt.text, "new typing");
        let up = |at_ms| Msg::Key {
            at_ms,
            key: Key::new(Code::Up),
            cursor: 0,
        };
        let recalled = v.step(up(1000));
        assert_eq!(
            recalled.ui.prompt.text.as_deref(),
            Some("original\ncomplete")
        );
        v.dispatch(Msg::Reconcile {
            base: "old composition base".into(),
            text: "composed é中".into(),
        });
        assert!(!v.editor_conflict);
        assert_eq!(v.core.prompt.text, "original\ncomplete");
        let recalled = v.step(up(1001));
        assert_eq!(recalled.ui.prompt.text.as_deref(), Some("composed é中"));
        v.dispatch(Msg::Done {
            id: 999,
            reply: crate::machine::Reply::Ok,
        });
        assert_eq!(v.core.prompt.text, "composed é中");
        v.dispatch(Msg::Edit(TextEdit {
            start: 0,
            end: 0,
            text: "x".into(),
        }));
        assert_eq!(v.core.prompt.text, "xcomposed é中");
    }

    fn answer(incarnation: &str, choice: Approval) -> Msg {
        let action = crate::Act::Answer {
            incarnation: incarnation.into(),
            run: 1,
            id: 1,
            choice,
        };
        Msg::Act { action }
    }
    #[test]
    fn reincarnated_numeric_question_ids_require_the_new_call_and_a_new_presentation() {
        for capabilities in [Capabilities::PAGE, Capabilities::TERMINAL] {
            for control_first in [false, true] {
                for answering in [false, true] {
                    let mut v = View::sample();
                    v.capabilities = capabilities;
                    let ask = |incarnation, call| approval(incarnation, 1, 1, call, call);
                    v.apply(ask("old-owner", "printf old"));
                    v.frame();
                    let old = v.presentation();
                    v.presented(old.clone());
                    if answering {
                        let commands = v.dispatch(answer("old-owner", Approval::Deny));
                        assert!(matches!(commands.as_slice(), [Cmd::Answer { .. }]));
                    }
                    let command = lh_core::command::Command {
                        name: "compact",
                        arg: None,
                    };
                    v.local.confirm("old cost confirmation".into(), command);
                    v.local.armed = Some((Key::new(Code::Esc), Moment::default()));
                    if control_first {
                        v.apply(AuthorityEvent::Control {
                            incarnation: "new-owner".into(),
                            run: Some(1),
                            seen: 19,
                        });
                        assert!(v.core.asking.is_empty());
                        assert!(v.presentation().is_none());
                    }
                    v.apply(ask("new-owner", "printf replacement"));
                    assert!(v.pending.is_empty(), "old command ids were fenced");
                    assert!(v.local.confirm.is_none());
                    assert!(v.local.armed.is_none());
                    assert_eq!(v.core.asking.len(), 1);
                    assert_eq!(v.core.asking[0].question.call, "printf replacement");
                    assert!(!v.core.asking[0].answering);
                    v.presented(old);
                    let allow = || answer("new-owner", Approval::AllowOnce);
                    assert!(v.dispatch(allow()).is_empty());
                    v.apply(AuthorityEvent::Resolved {
                        incarnation: "old-owner".into(),
                        run: 1,
                        id: 1,
                    });
                    assert_eq!(v.core.asking.len(), 1, "old resolution is not new consent");
                    v.frame();
                    v.presented(v.presentation());
                    let commands = v.dispatch(allow());
                    assert!(matches!(
                        commands.as_slice(),
                        [Cmd::Answer { incarnation, run: 1, question: 1, choice: Approval::AllowOnce, .. }]
                            if incarnation == "new-owner"
                    ));
                    assert!(v.dispatch(allow()).is_empty());
                    assert!(v.core.asking[0].answering, "pending until exact Resolved");
                }
            }
        }
    }

    #[test]
    fn only_an_included_question_panel_can_mint_terminal_consent() {
        for height in [1, 2, 3, 4, 5, 8, 24] {
            let mut v = plain(Size { width: 80, height });
            v.capabilities = Capabilities::TERMINAL;
            v.apply(approval("literal", 7, 3, "call", "literal call"));
            assert!(v.presentation().is_none(), "no assembled frame yet");
            let frame = v.frame();
            assert_eq!(frame.rows.len(), usize::from(height));
            assert_eq!(v.presentation().is_some(), height >= 8);
            v.presented(v.presentation());
            let commands = v.dispatch(Msg::Key {
                at_ms: 0,
                key: Key::new(Code::Char('y')),
                cursor: 0,
            });
            let answered = commands.iter().any(|cmd| {
                matches!(
                    cmd,
                    Cmd::Answer {
                        run: 7,
                        question: 3,
                        ..
                    }
                )
            });
            assert_eq!(answered, height >= 8);
        }
    }
    #[test]
    fn resized_or_successor_panels_cannot_reuse_a_flushed_receipt() {
        let mut v = View {
            capabilities: Capabilities::TERMINAL,
            ..View::sample()
        };
        let ask = |id| approval("literal", 7, id, &format!("call{id}"), "literal call");
        v.apply(ask(3));
        v.frame();
        let shown = v.presentation();
        v.presented(shown.clone());
        v.resize(Size {
            width: 80,
            height: 2,
        });
        v.frame();
        v.presented(shown);
        assert!(!v.consent());
        assert!(v.presentation().is_none());
        v.resize(Size {
            width: 80,
            height: 24,
        });
        v.frame();
        v.presented(v.presentation());
        v.apply(AuthorityEvent::Resolved {
            incarnation: "literal".into(),
            run: 7,
            id: 3,
        });
        v.apply(ask(4));
        assert!(!v.consent());
        assert!(v.presentation().is_none(), "successor was never assembled");
    }
}
