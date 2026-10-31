//! One view of a session as a value: the core it folds, the screen it shows it
//! on, and the identity it may control. A browser and a terminal both drive it
//! this way; nothing here reads a clock, writes a byte, or holds a host's path.
use crate::{
    Env, Size,
    line::{Line, Row, RowKind},
    pick::Pick,
    scene::Scene,
    state::{Core, Local, Program},
};
use lh_core::{
    authority::Question,
    conversation::Message,
    error::{Error, Result},
    event::{AuthorityEvent, Event, Snapshot},
    live::{Chunk, Kind as Live, Level, Phase},
    record::{Attempt, Entry, Outcome, PolicyRecord, Record, Settings},
    time::Moment,
    wire::{self, Recorded, RecordedMessage},
};
use std::{collections::BTreeSet, time::Duration};

/// The bytes of the streaming row a document poll carries. Queued prompts and
/// calls are boundary events and are never cut here.
pub const LIVE_CAP: usize = 64 * 1024;
/// The document contract's schema.
pub const SCHEMA: u32 = 1;

/// What a view is, as a value: the session as the core folds it, the screen it
/// is shown on, and the moment it reads the turn at. `now` is given by
/// `tick`, never read: a view that is not told the time shows the turn as it
/// last heard.
pub struct View {
    pub core: Core,
    pub local: Local,
    pub program: Program,
    /// The moment this view shows the turn at, from the last `tick`.
    pub now: Moment,
    /// The authority this view may control. A stale one is refused, never
    /// retargeted, so a late event cannot act on a newer process.
    pub(crate) incarnation: String,
    pub(crate) run: Option<u64>,
    pub(crate) seen: u64,
    pub(crate) connected: bool,
    pub(crate) busy: bool,
    /// The sequences whose text has already returned to the prompt.
    returned: BTreeSet<u64>,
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
    doc_cursor: Option<u64>,
    doc_gen: u64,
    /// The live block's generation as the last poll carried it.
    doc_live: Option<u64>,
    /// The prompt as the last state packet carried it: `text` crosses only
    /// when it changed.
    prompt_held: Option<String>,
    /// The highest warning sequence this view has shown: a status carries the
    /// bounded list again, and only what is newer than this is news. The
    /// owner numbers warnings and the server numbers its own notes, so each
    /// count has its own.
    warning_seq: u64,
    note_seq: u64,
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
        let mut core = Core::default();
        core.meta = env.meta;
        core.window = window;
        core.banner(&mut local, &program);
        let mut view = Self {
            core,
            local,
            program,
            now: Moment::default(),
            incarnation: String::new(),
            run: None,
            seen: 0,
            connected: true,
            busy: false,
            returned: BTreeSet::new(),
            ended: None,
            next_id: 0,
            snippet: None,
            doc_cursor: None,
            doc_gen: 0,
            doc_live: None,
            prompt_held: None,
            warning_seq: 0,
            note_seq: 0,
        };
        view.rebuild();
        view
    }
    /// The screen this view is shown on.
    pub fn size(&self) -> Size {
        Size {
            width: self.local.width.min(usize::from(u16::MAX)) as u16,
            height: self.local.height.min(usize::from(u16::MAX)) as u16,
        }
    }
    /// The screen changed: the banner is rebuilt for the new width and height,
    /// and the transcript is wrapped again.
    pub fn resize(&mut self, size: Size) {
        self.local.width = usize::from(size.width.max(1));
        self.local.height = usize::from(size.height.max(1));
        self.core.banner(&mut self.local, &self.program);
    }
    /// The moment the view shows the running turn at.
    pub fn tick(&mut self, now_ms: u64) {
        self.now = Moment::from_millis(now_ms);
    }
    /// Start this view again: nothing shown, nothing controlled. The ids
    /// carry on, so a reply to a command from before the reset matches no
    /// command this view emits after it.
    pub fn reset(&mut self) {
        let next_id = self.next_id;
        let generation = self.core.generation.wrapping_add(1);
        let env = Env {
            meta: self.core.meta.clone(),
            window: Some(self.core.budget()),
        };
        *self = Self::new(env, self.program, self.size());
        self.next_id = next_id;
        // The window's generation carries on: a page rebuilds on a reset, and
        // a counter that started again could not tell.
        self.core.generation = generation;
    }
    /// Fold one authority event. Every event this build knows is handled here;
    /// a newer authority's `Unknown` is ignored rather than failing the stream.
    pub fn apply(&mut self, event: AuthorityEvent) {
        match event {
            AuthorityEvent::Snapshot(snapshot) => self.snapshot(&snapshot, false),
            AuthorityEvent::Reset { snapshot } => self.snapshot(&snapshot, true),
            AuthorityEvent::Recorded { at, record } => {
                self.seen = at;
                self.fold(record);
            }
            AuthorityEvent::Live { at, live } => {
                self.seen = at;
                self.live(live);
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
                self.run = Some(run);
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
                self.run = run;
                self.seen = seen;
            }
            AuthorityEvent::Status {
                run,
                busy,
                warming,
                warming_usage,
                warm_requests,
                failure,
                warnings,
                queued: _,
                returned,
                log_failed,
            } => {
                self.core.log_failed = log_failed;
                self.core.warming = warming;
                self.core.warming_usage = warming_usage;
                self.core.warm_requests = warm_requests;
                self.run = run;
                match busy {
                    true => self.running(),
                    false => self.stopped(),
                }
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
    /// The frame this view draws: the core's window at this screen's width,
    /// under the banner, above the input. Width lives here and in `grid`, and
    /// never in the transcript.
    pub fn scene(&mut self) -> Scene<'static> {
        let frame = self.core.frame(&mut self.local, self.now, &self.program);
        let scene = frame.scene();
        // A page has no bell and no notification center: the bytes the core
        // would hand a terminal are dropped rather than kept.
        let _ = self.core.take_notification();
        scene
    }
    /// The document this page draws, as one poll: what the window holds, or
    /// what follows the last poll, the window's first id, and the live rows
    /// when they changed. `gen` changes on a rebuild, and a page that sees it
    /// change drops every element it holds.
    pub fn doc(&mut self) -> serde_json::Value {
        let building = self.doc_cursor.is_none() || self.doc_gen != self.core.generation;
        let held = self.doc_cursor.unwrap_or(0);
        let mut rows = Vec::new();
        for row in self.core.window() {
            if !building && row.id <= held {
                continue;
            }
            rows.push(row_json(row));
            self.doc_cursor = Some(row.id);
        }
        let live = match self.doc_live {
            Some(sent) if sent == self.core.live_gen && !building => serde_json::Value::Null,
            _ => {
                let tail = self.core.tail(self.now);
                self.doc_live = Some(self.core.live_gen);
                serde_json::Value::Array(tail.iter().map(live_json).collect())
            }
        };
        self.doc_gen = self.core.generation;
        serde_json::json!({
            "schema": SCHEMA,
            "gen": self.core.generation,
            "window_first": self.core.window_first,
            "live_gen": self.core.live_gen,
            "earlier": self.core.earlier().map(|line| line.text()),
            "rows": rows,
            "live": live,
        })
    }
    /// The state packet: what the page's chrome shows, and the identity it
    /// may control. Every word comes from the core.
    pub fn state(&mut self) -> serde_json::Value {
        let draft = self.core.prompt.text.clone();
        let cursor = self.core.prompt.cursor;
        // The draft crosses when it changed, and once: a poll that says the
        // same thing carries no text at all.
        let changed = self.prompt_held.as_deref() != Some(draft.as_str());
        if changed {
            self.prompt_held = Some(draft.clone());
        }
        let queued = self.core.pending.len();
        let approval = self.core.asking.front().map(|ask| {
            serde_json::json!({
                "id": ask.question.id,
                "run": ask.question.run,
                "further": self.core.asking.len().saturating_sub(1),
                "lines": self.core.approval_lines().iter().map(line_json).collect::<Vec<_>>(),
            })
        });
        let pick = self.local.pick.as_ref().map(Pick::state);
        let mut session = serde_json::json!({
            "program": self.program.name,
            "title": self.program.title,
            "version": self.program.version,
            "id": self.core.meta.id,
            "name": self.core.meta.name,
            "head": self.core.meta.head,
            "environment": self.core.meta.environment,
            "compact_at": self.core.meta.compact_at,
            "auto": self.core.meta.auto,
            "http": self.core.meta.http,
        });
        if let Some(colors) = (self.core.meta.colors.as_ref())
            .and_then(|colors| page_colors(colors, &self.core.meta.id))
            && let Some(object) = session.as_object_mut()
        {
            object.insert("colors".into(), colors);
        }
        let elapsed = self
            .core
            .since
            .map(|since| self.now.since(since))
            .unwrap_or(0);
        let phase = self.core.phase_token(Duration::from_millis(elapsed));
        let tokens = self.core.status_tokens(self.local.pick.is_some());
        serde_json::json!({
            "schema": SCHEMA,
            "gen": self.core.generation,
            "title": self.title(),
            "identity": {
                "incarnation": self.incarnation,
                "run": self.run,
                "seen": self.seen,
            },
            "session": session,
            "turn": {
                "busy": self.busy,
                "elapsed_ms": elapsed,
            },
            "status": phase.iter().chain(&tokens).map(|token| {
                serde_json::json!({
                    "text": token.text,
                    "style": style_name(token.style),
                    "action": token.action,
                    "rank": token.rank,
                })
            }).collect::<Vec<_>>(),
            "message": self.core.message,
            "connection": self.connected,
            "usage": {
                "turn": self.core.turn.prompt + self.core.turn.completion,
                "total": self.core.usage.prompt + self.core.usage.completion,
            },
            "prompt": {
                "changed": changed,
                "text": if changed {
                    serde_json::Value::String(draft)
                } else {
                    serde_json::Value::Null
                },
                "cursor": cursor,
                "limit": crate::prompt::INPUT_LIMIT,
            },
            "queued": { "count": queued },
            "approval": approval,
            "pick": pick,
        })
    }
    /// The window title: the program, and the session's name beside it.
    pub fn title(&self) -> String {
        match self.core.meta.name.as_deref() {
            Some(name) => format!("{} \u{b7} {name}", self.program.name),
            None => self.program.name.into(),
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
    /// The authority this view hears from now. A new one counts its returned
    /// prompts and warnings from the start again, so what an older one
    /// already said is forgotten rather than taken for this one's.
    fn adopt(&mut self, incarnation: &str) {
        if self.incarnation != incarnation {
            self.incarnation = incarnation.to_owned();
            self.returned.clear();
            self.warning_seq = 0;
            self.note_seq = 0;
        }
    }
    /// A bounded snapshot, or a reset's: discard what was shown and start from
    /// what the authority says it holds.
    fn snapshot(&mut self, snapshot: &Snapshot, reset: bool) {
        self.rebuild();
        self.core.select(&mut self.local, self.now);
        self.adopt(&snapshot.incarnation);
        self.run = snapshot.run;
        self.seen = snapshot.seen;
        self.busy = snapshot.busy;
        self.core.following = snapshot.busy;
        self.ended = None;
        if reset {
            self.core.note("the view was reset");
        }
    }
    /// A log record, as the wire carries it, folded by the core.
    pub(crate) fn fold(&mut self, record: Recorded) {
        let turns = matches!(record, Recorded::Started { .. });
        let ends = matches!(record, Recorded::Done(_));
        let record = match record {
            Recorded::Message { message } => Record::Message {
                message: message_of(message),
            },
            Recorded::Policy(policy) => Record::Policy(PolicyRecord {
                tool_call_id: policy.tool_call_id,
                command: policy.command,
                mcp: policy.mcp,
                agent: None,
                decision: policy.decision,
                rule: None,
                why: policy.why,
                approval: policy.approval,
            }),
            // The rewritten messages never cross: the fold marks the rewrite,
            // and a view that must show its tail is reset and reads it again.
            Recorded::Edit { rewound: _ } => Record::Edit {
                messages: Vec::<Entry>::new(),
            },
            Recorded::Settings(settings) => Record::Settings(Settings {
                name: settings.name,
                profile: settings.profile,
                effort: settings.effort,
                environment: None,
            }),
            Recorded::Started { at_ms } => Record::Started { at_ms },
            Recorded::Attempt(attempt) => Record::Attempt(Attempt {
                attempt: attempt.attempt,
                http_status: attempt.http_status,
                error: attempt.error,
                detail: None,
                at: None,
                bytes: attempt.bytes,
                ms: attempt.ms,
                retry_ms: attempt.retry_ms,
                output_ms: attempt.output_ms,
                answer_ms: attempt.answer_ms,
                usage: attempt.usage,
                timings: attempt.timings,
                body_sha256: String::new(),
                unsent_thinking: attempt.unsent_thinking,
                cost_usd_estimate: attempt.cost_usd_estimate,
            }),
            Recorded::Warm(warm) => Record::Warm(warm),
            // A child's profile is in the child's own log.
            Recorded::Child { name } => Record::Child {
                name,
                profile: String::new(),
            },
            Recorded::Done(done) => Record::Done {
                outcome: done.outcome,
                error: done.error,
                detail: done.detail,
                at: None,
                ms: done.ms,
                at_ms: done.at_ms,
            },
        };
        self.core.update(Event::Record(record), self.now);
        if turns {
            self.running();
        }
        if ends {
            self.busy = false;
        }
    }
    /// The run this view shows ended: nothing times it, nothing pins the
    /// transcript to it, and no phase or running call stays on screen, even
    /// when the run left no `Done` to say so.
    pub(crate) fn stopped(&mut self) {
        self.busy = false;
        self.core.unfollowed();
        self.core.following = false;
        self.core.since = None;
        self.core.unanswered();
    }
    /// A turn runs, in another view: this one knows it runs, not what its model
    /// is doing, and times it from when it heard.
    pub(crate) fn running(&mut self) {
        self.busy = true;
        self.core.following = true;
        if self.core.since.is_none() {
            self.core.since = Some(self.now);
        }
    }
    /// One live line of the run writing it.
    fn live(&mut self, live: Live) {
        let event = match live {
            Live::State { name } => match name {
                Phase::Requested => Event::Requested,
                Phase::Generating => Event::Generating,
                Phase::Dropping => Event::Dropped,
                Phase::Compacting => Event::Compacting,
            },
            Live::Delta {
                kind,
                content,
                elapsed_ms,
            } => match kind {
                Chunk::Text => Event::Text { content },
                // Reasoning text never arrives; the delta is its presence.
                Chunk::Reasoning => Event::Reasoning {
                    content,
                    elapsed_ms: elapsed_ms.unwrap_or(0),
                },
            },
            Live::Note { content, level } => match level {
                Level::Warning => Event::Warning { content },
                Level::Detail => Event::Note { content },
            },
            Live::Compacted { removed, failure } => Event::Compacted { removed, failure },
            Live::Approval {
                id,
                tool_call_id,
                call,
                why,
                child,
            } => Event::Approval {
                incarnation: self.incarnation.clone(),
                run: self.run.unwrap_or(0),
                id,
                tool_call_id,
                call,
                why,
                child,
            },
            Live::Resolved { id } => Event::Resolved { id },
            Live::Returned { sequence, text } => Event::Returned {
                incarnation: self.incarnation.clone(),
                sequence,
                text,
            },
            // The turn's own `Done` record draws the line; the live end says
            // only where in the log it lands.
            Live::TurnEnd { .. } => return,
        };
        self.core.update(event, self.now);
    }
    /// Text the authority did not send comes back to the prompt, once per
    /// sequence, however often a status repeats it.
    fn restored(&mut self, sequence: u64, text: String) {
        if self.returned.insert(sequence) {
            self.core.returned(vec![text]);
        }
    }
    /// The run that ended, as a status reports it when the log holds no `Done`
    /// of its own: its record ends the turn on screen, and the failure names
    /// itself on the status line.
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
                    ms: done.ms,
                    at_ms: done.at_ms,
                }),
                self.now,
            );
        }
        let result = failure_result(failure);
        self.core.finished(&result);
        self.busy = false;
        self.core.following = false;
    }
    /// Nothing is shown: the transcript starts again, and the page is told so
    /// by the window's generation.
    fn rebuild(&mut self) {
        self.core.reset_transcript();
        self.core.banner(&mut self.local, &self.program);
        self.doc_cursor = None;
    }
}

/// A message as the wire carries it, as the fold reads it: what the provider
/// needs back as it came did not cross, and no row shows it.
fn message_of(message: RecordedMessage) -> Message {
    Message {
        role: message.role,
        content: message.content,
        tool_calls: message.tool_calls,
        tool_call_id: message.tool_call_id,
        reasoning: None,
        provider_state: None,
        result: message.result,
        prompt: message.prompt,
        files: message.files,
    }
}

/// What a run that ended reports, in the shape the fold takes: an outcome, or
/// the name of the error the authority may not spell out.
fn failure_result(failure: &wire::Failed) -> Result<Outcome> {
    match failure.error.as_deref() {
        None => Ok(failure.outcome.unwrap_or(Outcome::Completed)),
        Some("Cancelled") => Err(Error::new(Error::CANCELLED)),
        Some("SessionChanged") => Err(Error::new("SessionChanged")),
        Some("SessionBusy") => Err(Error::new("SessionBusy")),
        Some(_) => Err(Error::new("RemoteTurnFailed")),
    }
}

/// One transcript row as the document contract carries it: its id and kind,
/// its runs, and the links its text holds.
/// The colours a page starts from: only RGB crosses, since a palette index
/// belongs to the terminal that draws it. The accent is the one the session's
/// id picks, as in the terminal, so every view of one session wears the same.
fn page_colors(colors: &lh_core::color::Colors, id: &str) -> Option<serde_json::Value> {
    let named = [
        ("accent", colors.accent.pick(id)),
        ("foreground", colors.foreground),
        ("secondary", colors.secondary),
        ("background", colors.background),
    ];
    let rgb: serde_json::Map<_, _> = (named.into_iter())
        .filter_map(|(name, color)| Some((name.to_owned(), color.hex()?.into())))
        .collect();
    (!rgb.is_empty()).then_some(serde_json::Value::Object(rgb))
}

fn row_json(row: &Row) -> serde_json::Value {
    let mut object = serde_json::json!({
        "id": row.id,
        "kind": row.kind.name(),
        "space": match row.space {
            crate::line::Spacing::User => "user",
            crate::line::Spacing::Text => "text",
            crate::line::Spacing::Call => "call",
        },
        "runs": row.line.0.iter().map(|(style, text)| {
            serde_json::json!({ "s": style_name(*style), "t": text })
        }).collect::<Vec<_>>(),
        "links": row.links.iter().map(|link| {
            serde_json::json!({ "start": link.start, "end": link.end, "href": link.href })
        }).collect::<Vec<_>>(),
    });
    let Some(fields) = object.as_object_mut() else {
        return object;
    };
    match &row.kind {
        RowKind::Heading { level } => {
            fields.insert("level".into(), serde_json::json!(level));
        }
        RowKind::List {
            depth,
            ordered,
            marker,
        } => {
            fields.insert("depth".into(), serde_json::json!(depth));
            fields.insert("ordered".into(), serde_json::json!(ordered));
            fields.insert("marker".into(), serde_json::json!(marker));
        }
        RowKind::FenceOpen { lang } => {
            fields.insert("lang".into(), serde_json::json!(lang));
        }
        RowKind::Table { header, cells } => {
            fields.insert("header".into(), serde_json::json!(header));
            fields.insert(
                "cells".into(),
                serde_json::json!(
                    cells
                        .iter()
                        .map(|cell| cell
                            .0
                            .iter()
                            .map(|(style, text)| {
                                serde_json::json!({ "s": style_name(*style), "t": text })
                            })
                            .collect::<Vec<_>>())
                        .collect::<Vec<_>>()
                ),
            );
        }
        RowKind::Call {
            tool,
            status,
            artifact,
        } => {
            fields.insert("tool".into(), serde_json::json!(tool.name()));
            fields.insert(
                "status".into(),
                serde_json::json!(match status {
                    crate::line::CallStatus::Running => "running",
                    crate::line::CallStatus::Done => "done",
                    crate::line::CallStatus::Attention => "attention",
                }),
            );
            fields.insert("artifact".into(), serde_json::json!(artifact));
        }
        RowKind::Note { level } => {
            fields.insert(
                "level".into(),
                serde_json::json!(match level {
                    Level::Warning => "warning",
                    Level::Detail => "detail",
                }),
            );
        }
        RowKind::Queued { ordinal } => {
            fields.insert("ordinal".into(), serde_json::json!(ordinal));
        }
        _ => {}
    }
    object
}

/// One live row: the streaming text, a running call, or a queued prompt. It
/// carries no id, and the streaming row is capped: it is the only row a
/// delta can grow without a boundary event.
fn live_json(row: &Row) -> serde_json::Value {
    let mut object = row_json(row);
    if let Some(fields) = object.as_object_mut() {
        fields.remove("id");
        if matches!(row.kind, RowKind::Paragraph) {
            let text = row.line.text();
            if text.len() > LIVE_CAP {
                let mut runs = Vec::new();
                let mut left = LIVE_CAP;
                for (style, text) in &row.line.0 {
                    let take = bound(text, left);
                    if take > 0 {
                        runs.push(serde_json::json!({
                            "s": style_name(*style),
                            "t": &text[..take],
                        }));
                    }
                    left = left.saturating_sub(take);
                }
                fields.insert("runs".into(), serde_json::json!(runs));
            }
        }
    }
    object
}

/// The byte length of the longest prefix of `text` that is at most `limit`
/// and ends on a character boundary: a cap never cuts a character in half.
fn bound(text: &str, limit: usize) -> usize {
    let mut end = 0;
    for (at, ch) in text.char_indices() {
        if at + ch.len_utf8() > limit {
            break;
        }
        end = at + ch.len_utf8();
    }
    end
}

/// One line's spans, as a nested row's runs.
fn line_json(line: &Line) -> serde_json::Value {
    serde_json::json!(
        line.0
            .iter()
            .map(|(style, text)| serde_json::json!({ "s": style_name(*style), "t": text }))
            .collect::<Vec<_>>()
    )
}

/// A style's name on the wire.
pub fn style_name(style: crate::line::Style) -> &'static str {
    match style {
        crate::line::Style::Plain => "plain",
        crate::line::Style::User => "user",
        crate::line::Style::Secondary => "secondary",
        crate::line::Style::Accent => "accent",
        crate::line::Style::Name => "name",
        crate::line::Style::Bold => "bold",
        crate::line::Style::Italic => "italic",
        crate::line::Style::BoldItalic => "bold_italic",
        crate::line::Style::Link => "link",
        crate::line::Style::Code => "code",
        crate::line::Style::Badge => "badge",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::meta::Meta;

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
            assert!(page.get("secondary").is_none() && page.get("background").is_none());
            let accent = colors.accent.pick(id).hex();
            assert_eq!(page["accent"].as_str().map(str::to_owned), accent, "{id}");
        }
        assert_eq!(page_colors(&lh_core::color::Colors::default(), "one"), None);
        // The facts carry the config's colours as it spells them.
        let back = serde_json::from_value(serde_json::to_value(&colors).unwrap()).unwrap();
        assert_eq!(colors, back);
    }
    use lh_core::wire::{Done, RecordedSettings};

    fn program() -> Program {
        Program {
            name: "lh",
            title: "lever harness",
            version: "0.0.0",
        }
    }
    fn view() -> View {
        let meta = Meta {
            id: "abcd1234".into(),
            name: Some("parser".into()),
            environment: "bash -c".into(),
            ..Meta::default()
        };
        View::new(
            Env { meta, window: None },
            program(),
            Size {
                width: 40,
                height: 10,
            },
        )
    }
    fn snapshot() -> Snapshot {
        Snapshot {
            incarnation: "inc-7".into(),
            run: Some(4),
            seen: 0,
            busy: false,
            cursor: Default::default(),
        }
    }
    fn text(record: Recorded, at: u64) -> AuthorityEvent {
        AuthorityEvent::Recorded { at, record }
    }
    fn user(content: &str) -> AuthorityEvent {
        text(
            Recorded::Message {
                message: RecordedMessage {
                    role: lh_core::conversation::Role::User,
                    content: Some(content.into()),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    result: None,
                    prompt: None,
                    files: Vec::new(),
                },
            },
            1,
        )
    }
    fn assistant(content: &str) -> AuthorityEvent {
        text(
            Recorded::Message {
                message: RecordedMessage {
                    role: lh_core::conversation::Role::Assistant,
                    content: Some(content.into()),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    result: None,
                    prompt: None,
                    files: Vec::new(),
                },
            },
            2,
        )
    }
    fn done() -> AuthorityEvent {
        text(
            Recorded::Done(Done {
                outcome: Some(Outcome::Completed),
                error: None,
                detail: None,
                ms: 1_500,
                at_ms: None,
            }),
            3,
        )
    }
    fn rows(view: &mut View) -> Vec<String> {
        (view.scene().rows)
            .iter()
            .map(|row| row_text(&row.spans))
            .collect()
    }
    fn row_text(spans: &[crate::scene::Span<'_>]) -> String {
        spans.iter().map(|span| span.text.as_ref()).collect()
    }

    #[test]
    fn a_turn_shows_its_prompt_its_reply_and_its_end() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        for event in [user("hello"), assistant("hi there"), done()] {
            view.apply(event);
        }
        let shown = rows(&mut view);
        let at = |needle: &str| {
            shown
                .iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle} is not on screen: {shown:?}"))
        };
        assert!(at("hello") < at("hi there"), "the reply follows the prompt");
        assert!(at("hi there") < at("1.5s"), "the turn ends under its reply");
        assert_eq!(view.seen, 3, "the last record's offset is the boundary");
    }

    #[test]
    fn a_snapshot_names_the_authority_and_a_reset_starts_again() {
        let mut view = view();
        view.apply(user("hello"));
        assert!(rows(&mut view).iter().any(|row| row.contains("hello")));
        view.apply(AuthorityEvent::Reset {
            snapshot: snapshot(),
        });
        let state = view.state();
        assert_eq!(state["identity"]["incarnation"], "inc-7");
        assert_eq!(state["identity"]["run"], 4);
        assert_eq!(state["identity"]["seen"], 0);
        assert!(!rows(&mut view).iter().any(|row| row.contains("hello")));
    }

    #[test]
    fn a_document_poll_carries_what_follows_the_last_one() {
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        view.apply(user("hello"));
        let first = view.doc();
        assert_eq!(first["schema"], 1);
        let rows = first["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{first}");
        assert_eq!(rows[0]["kind"], "user");
        assert_eq!(rows[0]["space"], "user");
        assert!(first["window_first"].is_number());
        let second = view.doc();
        assert!(second["rows"].as_array().unwrap().is_empty(), "{second}");
        assert_eq!(second["gen"], first["gen"], "no rebuild between polls");
        // A rebuild sends the window again, under a new generation.
        view.apply(AuthorityEvent::Reset {
            snapshot: snapshot(),
        });
        let rebuilt = view.doc();
        assert_ne!(rebuilt["gen"], first["gen"]);
    }

    #[test]
    fn the_live_cap_cuts_between_characters_and_no_further() {
        let mut view = view();
        view.apply(AuthorityEvent::Recorded {
            at: 1,
            record: Recorded::Started { at_ms: 0 },
        });
        // Two bytes a character, so a cap of an odd length lands inside one.
        let content: String = "\u{e9}".repeat(LIVE_CAP);
        view.apply(AuthorityEvent::Live {
            at: 2,
            live: Live::Delta {
                kind: Chunk::Text,
                content,
                elapsed_ms: Some(10),
            },
        });
        let doc = view.doc();
        let live = doc["live"].as_array().expect("a live block");
        let text: String = (live.iter())
            .filter_map(|row| row["runs"].as_array())
            .flatten()
            .filter_map(|run| run["t"].as_str())
            .collect();
        assert!(text.len() <= LIVE_CAP, "the cap holds: {}", text.len());
        assert!(
            text.len() > LIVE_CAP - 3,
            "the cap is filled: {}",
            text.len()
        );
        assert!(
            text.chars().all(|ch| ch == '\u{e9}'),
            "no character is cut in half"
        );
    }
    #[test]
    fn a_reasoning_delta_shows_as_activity_and_no_row() {
        let mut view = view();
        view.apply(AuthorityEvent::Recorded {
            at: 1,
            record: Recorded::Started { at_ms: 0 },
        });
        // The wire redacts the text itself; a view that was handed one anyway
        // still shows no row of it, because the fold reads only its presence.
        view.apply(AuthorityEvent::Live {
            at: 2,
            live: Live::Delta {
                kind: Chunk::Reasoning,
                content: "synthetic-secret".into(),
                elapsed_ms: Some(20),
            },
        });
        let shown = rows(&mut view);
        assert!(
            shown.iter().any(|row| row.contains("working")),
            "the activity word names the turn: {shown:?}"
        );
        assert!(
            !shown.join("\n").contains("synthetic-secret"),
            "no reasoning text reaches a row: {shown:?}"
        );
    }
    #[test]
    fn the_clock_is_the_one_a_tick_gave() {
        let mut view = view();
        view.apply(AuthorityEvent::Recorded {
            at: 1,
            record: Recorded::Started { at_ms: 0 },
        });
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
        assert_eq!(
            view.scene().size,
            Size {
                width: 40,
                height: 10
            }
        );
        view.resize(Size {
            width: 20,
            height: 10,
        });
        let scene = view.scene();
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
        view.apply(AuthorityEvent::Meta {
            facts: Meta {
                name: Some("renamed".into()),
                head: "profile model".into(),
                ..Meta::default()
            },
            auto: true,
        });
        assert_eq!(view.core.meta.name.as_deref(), Some("renamed"));
        assert_eq!(view.core.meta.head, "profile model");
        assert!(view.core.meta.auto, "the authority's own flag crosses");
        let state = view.state();
        assert_eq!(state["session"]["name"], "renamed");
        assert_eq!(state["session"]["auto"], true);
        // A meta with no name clears the one before it.
        view.apply(AuthorityEvent::Meta {
            facts: Meta::default(),
            auto: false,
        });
        assert_eq!(view.core.meta.name, None);
        assert!(!view.core.meta.auto);
    }

    #[test]
    fn idle_status_restores_authoritative_warming_totals_after_a_partial_replay() {
        use lh_core::{
            record::Warm,
            usage::{Usage, UsageTotal},
            warming,
        };
        let mut view = view();
        view.apply(AuthorityEvent::Snapshot(snapshot()));
        let warm = Warm {
            at_ms: 20,
            phase: warming::Phase::Idle,
            source: 10,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(
                    Usage::parse(&serde_json::json!({
                        "prompt_tokens": 100, "completion_tokens": 1, "cost": 0.25,
                    }))
                    .unwrap(),
                ),
                ..Attempt::default()
            },
        };
        view.apply(text(Recorded::Warm(warm.clone()), 20));
        let inference = view.core.usage.clone();
        let mut total = UsageTotal::default();
        for _ in 0..7 {
            warm.count(&mut total);
        }
        let warming = warming::Status {
            state: warming::State::Scheduled,
            reason: Some("idle window".into()),
            next_at_ms: Some(1_000),
            decision: None,
        };
        let status = || AuthorityEvent::Status {
            run: None,
            busy: false,
            warming: warming.clone(),
            warming_usage: total.clone(),
            warm_requests: 7,
            failure: None,
            warnings: Vec::new(),
            queued: Vec::new(),
            returned: Vec::new(),
            log_failed: false,
        };
        for _ in 0..2 {
            view.apply(status());
            assert_eq!(view.core.warming_usage, total);
            assert_eq!(view.core.warm_requests, 7);
            assert_eq!(view.core.usage, inference);
            assert_eq!(view.core.warming, warming);
            assert!(
                view.core.body.is_empty(),
                "warming is not a conversation row"
            );
            let state = view.state();
            assert!(
                state["status"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|token| { token["text"] == "cache warm scheduled" })
            );
        }
    }

    #[test]
    fn a_faulted_log_keeps_its_token_until_a_status_clears_it() {
        let mut view = view();
        let status = |log_failed| AuthorityEvent::Status {
            run: None,
            busy: false,
            warming: lh_core::warming::Status::default(),
            warming_usage: lh_core::usage::UsageTotal::default(),
            warm_requests: 0,
            failure: None,
            warnings: Vec::new(),
            queued: Vec::new(),
            returned: Vec::new(),
            log_failed,
        };
        let shown = |view: &View| {
            (view.core.status_tokens(false).iter())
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
        let status = |seq: u64, text: &str| AuthorityEvent::Status {
            run: None,
            busy: false,
            warming: lh_core::warming::Status::default(),
            warming_usage: lh_core::usage::UsageTotal::default(),
            warm_requests: 0,
            failure: None,
            warnings: vec![lh_core::authority::Notice {
                seq,
                level: Level::Warning,
                text: text.into(),
            }],
            queued: Vec::new(),
            returned: Vec::new(),
            log_failed: false,
        };
        view.apply(status(4, "lost the stream"));
        assert_eq!(view.core.message, "lost the stream");
        view.core.message.clear();
        // The same warning again, and an older one, say nothing.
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
        view.apply(AuthorityEvent::Recorded {
            at: 1,
            record: Recorded::Started { at_ms: 0 },
        });
        let first = view.state();
        assert_eq!(
            first["prompt"]["changed"], true,
            "an empty draft is the first news"
        );
        assert_eq!(first["prompt"]["text"], "");
        let steady = view.state();
        assert_eq!(steady["prompt"]["changed"], false);
        assert_eq!(
            steady["prompt"]["text"],
            serde_json::Value::Null,
            "no draft rides a steady poll"
        );
        // A key is news again.
        view.dispatch(crate::machine::Msg::Input {
            at_ms: 2,
            input: crate::input::Input::Key(lh_core::keys::Key::new(lh_core::keys::Code::Char(
                'a',
            ))),
        });
        let typed = view.state();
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
        let scene = view.scene();
        let first: Vec<String> = (scene.rows.iter())
            .map(|row| row_text(&row.spans))
            .collect();
        assert!(first.iter().any(|row| row.contains("work")), "{first:?}");
    }

    #[test]
    fn an_unknown_event_is_ignored_rather_than_failing() {
        let mut view = view();
        view.apply(AuthorityEvent::Unknown(serde_json::json!({
            "type": "from_a_newer_authority",
            "content": {"secret": "synthetic-secret"}
        })));
        let state = view.state().to_string();
        assert!(!state.contains("synthetic-secret"));
        assert!(!rows(&mut view).join("\n").contains("synthetic-secret"));
    }

    #[test]
    fn a_transport_loss_names_itself_and_its_recovery() {
        let mut view = view();
        view.apply(AuthorityEvent::Transport {
            connected: false,
            retry_ms: Some(4_000),
            refused: None,
        });
        assert_eq!(view.core.message, "reconnecting in 4s");
        assert!(!view.connected);
        view.apply(AuthorityEvent::Transport {
            connected: true,
            retry_ms: None,
            refused: None,
        });
        assert_eq!(view.core.message, "connected");
        assert!(view.connected);
        view.apply(AuthorityEvent::Transport {
            connected: false,
            retry_ms: None,
            refused: Some("another client holds the run".into()),
        });
        assert_eq!(view.core.message, "refused: another client holds the run");
    }

    #[test]
    fn returned_text_comes_back_once_however_often_a_status_says_it() {
        let mut view = view();
        let entry = lh_core::authority::Returned {
            receipt: lh_core::authority::Receipt {
                client: "browser".into(),
                id: 1,
                run: 2,
                queued: true,
            },
            text: "not sent".into(),
            sequence: 5,
        };
        let status = || AuthorityEvent::Status {
            run: Some(2),
            busy: true,
            warming: lh_core::warming::Status::default(),
            warming_usage: lh_core::usage::UsageTotal::default(),
            warm_requests: 0,
            failure: None,
            warnings: Vec::new(),
            queued: Vec::new(),
            returned: vec![entry.clone()],
            log_failed: false,
        };
        view.apply(status());
        assert_eq!(view.core.prompt.text, "not sent");
        view.core.prompt.set(String::new());
        view.apply(status());
        assert_eq!(view.core.prompt.text, "", "said once, applied once");
        // A new authority counts from the start again: its own fifth prompt
        // and its first warning are news.
        let warned = |seq| AuthorityEvent::Status {
            warnings: vec![lh_core::authority::Notice {
                seq,
                level: Level::Warning,
                text: format!("warning {seq}"),
            }],
            run: Some(2),
            busy: true,
            warming: lh_core::warming::Status::default(),
            warming_usage: lh_core::usage::UsageTotal::default(),
            warm_requests: 0,
            failure: None,
            queued: Vec::new(),
            returned: Vec::new(),
            log_failed: false,
        };
        view.apply(warned(3));
        view.apply(AuthorityEvent::Control {
            incarnation: "inc-8".into(),
            run: Some(2),
            seen: 0,
        });
        view.apply(status());
        assert_eq!(view.core.prompt.text, "not sent", "the new authority's");
        view.apply(warned(1));
        assert_eq!(view.core.message, "warning 1");
    }

    #[test]
    fn warnings_and_notes_count_apart_and_a_snapshot_line_shows() {
        let mut view = view();
        let notice = |level, seq: u64| {
            AuthorityEvent::Notice(lh_core::authority::Notice {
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
        let status = |busy| AuthorityEvent::Status {
            run: Some(2),
            busy,
            warming: lh_core::warming::Status::default(),
            warming_usage: lh_core::usage::UsageTotal::default(),
            warm_requests: 0,
            failure: None,
            warnings: Vec::new(),
            queued: Vec::new(),
            returned: Vec::new(),
            log_failed: false,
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
        let state = view.state();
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
            environment: "bash -c".into(),
            ..Meta::default()
        };
        let mut view = View::new(
            Env { meta, window: None },
            program(),
            Size {
                width: 60,
                height: 24,
            },
        );
        let scene = view.scene();
        let banner: Vec<String> = (scene.rows.iter())
            .filter(|row| row.block == crate::scene::Block::Banner)
            .map(|row| row_text(&row.spans))
            .collect();
        assert!(
            banner
                .iter()
                .any(|row| row.contains("lever harness v0.0.0")),
            "the banner opens the frame: {banner:?}"
        );
    }
}
