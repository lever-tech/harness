//! The words of each session block, borrowed from the owner's mirror.
pub(crate) mod calendar;
pub mod calls;
mod format;
mod index;
pub mod live;
mod table;

pub(super) use calls::going as call_going;

use super::{Arriving, Key, Shown, actions_active, arriving, thought_active};
use crate::{
    motion::{self, Crown},
    outline::Content,
};
use lh_core::conversation::Message;
use lh_front::{Line, line::Style, width::columns};
use lh_session::{
    client::Mirror,
    history::{Called, End, Id, Kind, Tried, Turn},
    record::Outcome,
};
use std::collections::BTreeMap;

/// The most columns a block's statement takes where a surface places no
/// width of its own: a page keeps the one row and does not wrap it.
const STATEMENT_MOST: usize = 200;

/// Local calendar information, supplied by the surface rather than read here.
#[derive(Clone, Copy, Debug, Default)]
pub struct Env {
    pub utc_offset_seconds: i32,
}

/// Bytes of the session's store that a block names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held<'a> {
    /// A file the conversation carries, with its type and size.
    File(&'a lh_core::media::Media),
    /// What a call wrote, kept as a value.
    Output(&'a lh_core::value::Ref),
}

/// One indexed, immutable view of the mirror for an outline layout.
pub struct Lines<'a> {
    mirror: &'a Mirror,
    env: &'a Env,
    /// The client's time, which a mark of work still going shows a frame of.
    now_ms: u64,
    /// How much of what is arriving these lines show: whole, until a client
    /// that shows text as it comes says otherwise.
    shown: Shown,
    /// When the words of what is arriving next paint something else, while
    /// they are still arriving: the same front `shown` draws them up to.
    arriving: Option<u64>,
    /// Where this client has seen each block's light stand, so that a light
    /// that has let go of a front goes on from the cell it was held on.
    phases: Option<&'a crate::page::Shine>,
    nodes: BTreeMap<Id, index::Entry<'a>>,
    between: BTreeMap<Id, index::Counts>,
    queued: BTreeMap<u64, &'a str>,
}

impl<'a> Lines<'a> {
    /// Index nodes and queued prompts once, before the outline asks for lines.
    pub fn new(mirror: &'a Mirror, env: &'a Env) -> Self {
        // The steps the reply arriving now will add: they are no records
        // yet, so the index is told what joins the trailing non-told run.
        let mut incoming = index::Arriving::default();
        let running = actions_active(mirror);
        let thinking = thought_active(mirror);

        for item in arriving(mirror).into_iter().take_while(|item| item.work()) {
            match item {
                Arriving::Thought => {
                    incoming.thoughts += 1;
                    incoming.going |= thinking;
                }
                Arriving::Call => {
                    incoming.calls += mirror.stream.calls.len().max(1);
                    incoming.going |= running;
                }
                Arriving::Text => {}
            }
        }

        let incoming = (incoming.thoughts > 0 || incoming.calls > 0).then_some(incoming);
        let index = index::nodes(incoming, mirror.history().nodes());

        Self {
            mirror,
            env,
            now_ms: 0,
            shown: Shown::whole(mirror),
            arriving: None,
            phases: None,
            nodes: index.nodes,
            between: index.between,
            queued: mirror
                .glance
                .queue
                .iter()
                .map(|input| (input.id, Message::written(&input.text, input.own)))
                .collect(),
        }
    }

    /// The same lines at `now_ms`: a mark of work still going shows the
    /// frame of then. Without a time it shows the first frame, still.
    pub fn at(mut self, now_ms: u64) -> Self {
        self.now_ms = now_ms;
        self
    }

    /// The same lines showing only what `shown` shows of what is arriving.
    pub fn showing(mut self, shown: Shown) -> Self {
        self.shown = shown;
        self
    }

    /// The same lines while their words are still arriving, painting
    /// something else next at `next`: a mark of work still going holds its
    /// crown at the front `shown` draws them up to until that moment.
    pub fn arriving(mut self, next: Option<u64>) -> Self {
        self.arriving = next;
        self
    }

    /// The same lines on the phases the client has seen their lights keep: a
    /// block whose words are whole carries on from the cell it was held on.
    pub(crate) fn phases(mut self, phases: &'a crate::page::Shine) -> Self {
        self.phases = Some(phases);
        self
    }

    /// What a block is, in a word: who said it, or what was done.
    pub fn kind(&self, key: &Key) -> &'static str {
        let id = match key {
            Key::Thinking => return "thought",
            Key::Calling => return "call",
            Key::Saying => return "answer",
            Key::Queued(_) => return "queued",
            Key::Between(_) | Key::Footer(_) => return "",
            Key::Node(id) => id,
        };

        match self.nodes.get(id).map(|entry| &entry.node.kind) {
            Some(Kind::User(_)) => "you",
            Some(Kind::Text(_)) => "answer",
            Some(Kind::Thought(_)) => "thought",
            // A child session is no process: a page shows its work as its own.
            Some(Kind::Call(called)) if calls::is_agent(called) => "agent",
            Some(Kind::Call(_)) => "call",
            Some(Kind::Failure(_)) => "failed",
            Some(Kind::Edit(_)) => "note",
            Some(Kind::Withheld(_)) => "withheld",
            Some(Kind::Work) => "work",
            Some(Kind::Turn(_)) | None => "",
        }
    }

    /// Returns recorded text without wrapping, clipping, markdown rendering or display facts.
    ///
    /// Of the two parts that can still be arriving, these lines say as much
    /// as they are showing — which is all of it unless a client that shows
    /// text as it comes has set a front. What is searched, joined, or gone
    /// to through these lines is therefore what is on the screen; what a
    /// person copies is taken from lines that show all of it.
    pub fn source(&self, key: &Key) -> String {
        let id = match key {
            Key::Thinking => {
                return trimmed(self.shown.of_reasoning(&self.mirror.stream.reasoning)).to_owned();
            }
            Key::Calling => return String::new(),
            Key::Saying => {
                return trimmed_markdown(self.shown.of_text(&self.mirror.stream.text)).to_owned();
            }
            Key::Queued(id) => {
                return trimmed(self.queued.get(id).copied().unwrap_or_default()).into();
            }
            // A list is copied as what is in it.
            Key::Between(_) => return String::new(),
            Key::Footer(_) => {
                return self
                    .words(key, 200)
                    .into_iter()
                    .chain(self.body(key, 200))
                    .map(|line| line.text())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            Key::Node(id) => id,
        };
        let Some(entry) = self.nodes.get(id) else {
            return String::new();
        };

        match &entry.node.kind {
            Kind::User(said) => trimmed(said.content.as_deref().unwrap_or_default()).to_owned(),
            Kind::Text(said) => {
                trimmed_markdown(said.content.as_deref().unwrap_or_default()).to_owned()
            }
            Kind::Thought(said) => {
                trimmed(said.reasoning.as_deref().unwrap_or_default()).to_owned()
            }
            Kind::Edit(edited) => trimmed(edited.summary().unwrap_or_default()).to_owned(),
            Kind::Failure(tried) => {
                let mut text = trimmed(tried.error.as_deref().unwrap_or_default()).to_owned();
                let detail = trimmed(tried.detail.as_deref().unwrap_or_default());

                if !detail.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(detail);
                }
                text
            }
            Kind::Withheld(refused) => {
                let mut text = format::withheld(refused);
                let detail = format::refused(refused);

                text.push('\n');
                text.push_str(&detail);
                text
            }
            Kind::Call(called) => calls::source(called),
            Kind::Work | Kind::Turn(_) => String::new(),
        }
    }

    /// A block's statement with no width: what it is and what the log
    /// recorded of it, in one bounded row. A block whose words are its own
    /// (a prompt, an answer, a note) says nothing here.
    pub fn statement(&self, key: &Key) -> String {
        let text = match key {
            Key::Thinking => thought_title(
                self.thinking_label(),
                &self.mirror.stream.reasoning,
                self.live_thought_ms(),
            ),
            Key::Calling => calling(&self.mirror.stream.calls),
            Key::Saying => String::new(),
            Key::Queued(id) => self
                .queued
                .get(id)
                .map_or_else(String::new, |text| format!("queued · {}", trimmed(text))),
            Key::Between(id) => self
                .between
                .get(id)
                .map_or_else(String::new, index::Counts::summary),
            Key::Footer(id) => self
                .turn(id)
                .and_then(|turn| {
                    format::footer_line(turn, self.mirror.glance.usage.billing, self.env)
                })
                .map_or_else(String::new, |(line, _)| line),
            Key::Node(id) => self
                .nodes
                .get(id)
                .map_or_else(String::new, |entry| self.statement_of(entry)),
        };

        bounded(&text)
    }

    /// A block's detail with no width: everything it holds below its
    /// statement, the log's own lines kept whole. A surface with a width of
    /// its own splits these itself.
    pub fn detail(&self, key: &Key) -> String {
        let id = match key {
            Key::Thinking => return trimmed(&self.mirror.stream.reasoning).to_owned(),
            Key::Saying => return trimmed_markdown(&self.mirror.stream.text).to_owned(),
            // A prompt waiting is its statement, and a list what it holds.
            Key::Queued(_) | Key::Calling | Key::Between(_) => return String::new(),
            Key::Footer(id) => return self.footer_detail(id),
            Key::Node(id) => id,
        };
        let Some(entry) = self.nodes.get(id) else {
            return String::new();
        };

        match &entry.node.kind {
            Kind::Call(called) => calls::detail(called),
            Kind::Failure(tried) => trimmed(tried.detail.as_deref().unwrap_or_default()).to_owned(),
            Kind::Edit(edited) => trimmed(edited.summary().unwrap_or_default()).to_owned(),
            Kind::Thought(said) => {
                trimmed(said.reasoning.as_deref().unwrap_or_default()).to_owned()
            }
            Kind::User(said) => {
                let mut text = trimmed(said.content.as_deref().unwrap_or_default()).to_owned();
                for file in &said.files {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("attached · {}", file.label()));
                }
                text
            }
            Kind::Text(said) => {
                trimmed_markdown(said.content.as_deref().unwrap_or_default()).to_owned()
            }
            Kind::Withheld(refused) => format::refused(refused),
            Kind::Work | Kind::Turn(_) => String::new(),
        }
    }

    /// Whether a block's detail carries what its head was drawn from, because
    /// the statement a surface with no width of its own bounds left it out: a
    /// call's request, where the one row could not hold it. A surface that has
    /// a width of its own reads its own row instead.
    pub fn carried(&self, key: &Key) -> bool {
        let Key::Node(id) = key else {
            return false;
        };

        match self.nodes.get(id).map(|entry| &entry.node.kind) {
            Some(Kind::Call(called)) => calls::carried(called),
            _ => false,
        }
    }

    /// The node's one row, where its words are not its own.
    fn statement_of(&self, entry: &index::Entry<'_>) -> String {
        match &entry.node.kind {
            Kind::Thought(said) => thought_title(
                "thought",
                said.reasoning.as_deref().unwrap_or_default(),
                said.thought_ms(),
            ),
            Kind::Call(called) => calls::statement(called),
            Kind::Failure(tried) => failure(tried, entry.retried),
            Kind::Edit(edited) => format::edit(edited),
            Kind::Withheld(refused) => format::withheld(refused),
            Kind::Work => entry.counts.summary(),
            _ => String::new(),
        }
    }

    /// The words of a thought's one row, whole: what it is and the first thing
    /// it says, as far as the reveal has shown it. `words` clips them to the
    /// width of the surface, and a mark of work still going crosses them.
    fn thinking(&self) -> String {
        title(
            self.thinking_label(),
            trimmed(self.shown.of_reasoning(&self.mirror.stream.reasoning)),
        )
    }

    /// Whether the words a block's head is drawn from are still being written,
    /// so that its row is drawn up to the front of them a character at a time.
    /// The thought's head is the only one that arrives that way; every other
    /// row says what a call is, whole, from the moment the log knows it.
    pub fn writing(&self, key: &Key) -> bool {
        let Key::Thinking = key else {
            return false;
        };

        thought_active(self.mirror) && !line_ended(&self.mirror.stream.reasoning)
    }

    /// Whether streamed reasoning is still actively arriving or already settled.
    fn thinking_label(&self) -> &'static str {
        if thought_active(self.mirror) {
            "thinking"
        } else {
            "thought"
        }
    }

    /// How long the reasoning arriving now has taken, where its phase is
    /// thinking and the owner's snapshot has a time to count on from.
    fn live_thought_ms(&self) -> Option<u64> {
        self.live_thought_ms_at(self.now_ms)
    }

    /// The same at `now_ms`.
    fn live_thought_ms_at(&self, now_ms: u64) -> Option<u64> {
        if !thought_active(self.mirror) {
            return None;
        }

        let status = self.mirror.status.as_ref()?;
        let elapsed = status
            .phase_elapsed_ms
            .saturating_add(now_ms.saturating_sub(self.mirror.status_ms()));

        Some(elapsed)
    }

    /// When the time shown on the live thought next reads differently, or
    /// where its clock can name no later time. The formatter writes whole
    /// seconds as `1s` and a tenth after them as `1.0s`, so the turn of a
    /// second changes at the next millisecond as well as at each tenth.
    fn thought_time_due(&self) -> Option<u64> {
        let elapsed = self.live_thought_ms_at(self.now_ms)?;
        let wait = if elapsed < 100 {
            100 - elapsed
        } else if elapsed < 60_000 {
            let rem = elapsed % 1000;
            if rem == 0 {
                1
            } else {
                let within = elapsed % 100;
                if within == 0 {
                    100
                } else {
                    100 - within
                }
            }
        } else if elapsed % 1000 == 0 {
            1000
        } else {
            1000 - elapsed % 1000
        };
        let now = self.now_ms.checked_add(wait)?;

        (self.live_thought_ms_at(now) != Some(elapsed)).then_some(now)
    }

    /// The turn a footer ends, where `id` names one.
    fn turn(&self, id: &Id) -> Option<&Turn> {
        match &self.nodes.get(id)?.node.kind {
            Kind::Turn(turn) => Some(turn),
            _ => None,
        }
    }

    /// What the end of a turn holds below its statement, with no width.
    fn footer_detail(&self, id: &Id) -> String {
        let Some(turn) = self.turn(id) else {
            return String::new();
        };
        let End::Done(done) = &turn.end else {
            return String::new();
        };
        format::ledger_detail(turn, done, self.env)
    }

    /// A block's words, before any mark of work still going is put to them.
    /// Every row it holds is named here, in reading order.
    fn words(&self, key: &Key, width: usize) -> Vec<Line> {
        let mut next = 0;
        match key {
            Key::Node(id) => self.node(id, width, &mut next),
            Key::Footer(id) => match self.turn(id) {
                Some(turn) => format::footer(
                    turn,
                    self.mirror.glance.usage.billing,
                    self.env,
                    width,
                    &mut next,
                ),
                None => Vec::new(),
            },
            Key::Thinking => timed_row(
                self.thinking(),
                measured_time(self.live_thought_ms()),
                width,
                &mut next,
            ),
            Key::Calling => {
                let line = Line::new(Style::Muted, &calling(&self.mirror.stream.calls)).clip(width);
                vec![line.own(format::take(&mut next))]
            }
            Key::Saying => format::markdown(
                trimmed_markdown(self.shown.of_text(&self.mirror.stream.text)),
                width,
                &mut next,
            ),
            Key::Queued(id) => self.queued.get(id).map_or_else(Vec::new, |text| {
                let note = format!("queued · {}", trimmed(text));

                format::text(&note, Style::Muted, width, &mut next)
            }),
            Key::Between(id) => self.between.get(id).map_or_else(Vec::new, |counts| {
                format::text(&counts.summary(), Style::Muted, width, &mut next)
            }),
        }
    }

    /// Whether the block shows work still going: a call the log let run and a
    /// tool owes its result, the reply still arriving, and whatever list holds
    /// either. Nothing moves once the owner reports no phase, so a call that
    /// waits on a person is still.
    pub fn active(&self, key: &Key) -> bool {
        if !actions_active(self.mirror) {
            return false;
        }

        match key {
            Key::Thinking => thought_active(self.mirror),
            Key::Calling => self.mirror.stream.calling || !self.mirror.stream.calls.is_empty(),
            Key::Saying | Key::Queued(_) | Key::Footer(_) => false,
            Key::Between(id) => self.between.get(id).is_some_and(index::Counts::shines),
            Key::Node(id) => self
                .nodes
                .get(id)
                .is_some_and(|entry| entry.counts.shines()),
        }
    }

    /// The cells of `key`'s own row the reveal has shown, while the words it
    /// is drawn from are still being written inside the `room` the row has:
    /// where a crown is held, and `None` where the light is the row's own.
    pub(crate) fn front(&self, key: &Key, room: usize) -> Option<usize> {
        if !self.writing(key) {
            return None;
        }

        let cells = columns(&self.thinking());
        let slot = time_slot(measured_time(self.live_thought_ms()).as_deref());
        let width = match key {
            Key::Thinking => timed_room(room, slot),
            _ => room,
        };

        (cells < width).then_some(cells)
    }

    /// Where the mark of work still going stands on `key`'s row: held at the
    /// front of words still being written inside the row, or let go of it once
    /// they are whole or have filled the row.
    pub(crate) fn crown(&self, key: &Key, room: usize) -> Option<Crown> {
        if !self.active(key) {
            return None;
        }

        match self.front(key, room) {
            Some(cells) => Some(Crown::Held {
                cells,
                next: self.arriving,
            }),
            None => Some(Crown::LetGo),
        }
    }

    /// How far the light of `key` stands off the frame's own phase.
    fn phase(&self, key: &Key) -> u64 {
        self.phases.map_or(0, |phases| phases.phase(key))
    }

    /// What a surface marks of a block besides its words: `fault` where a
    /// call ended other than cleanly or the turn a footer ends failed,
    /// `ask` where a call waits for the person now. Empty where none holds.
    pub fn tone(&self, key: &Key) -> &'static str {
        match key {
            Key::Footer(id) => match self.turn(id).map(|turn| &turn.end) {
                Some(End::Done(done)) if done.outcome == Outcome::Failed => "fault",
                _ => "",
            },
            Key::Node(id) => match self.nodes.get(id).map(|entry| &entry.node.kind) {
                Some(Kind::Call(called)) if calls::failed(called) => "fault",
                Some(Kind::Call(called)) if self.asking(called) => "ask",
                _ => "",
            },
            _ => "",
        }
    }

    /// The bytes a block holds that a person may open whole: the files a
    /// prompt attached, the files a call showed the model, and a call's
    /// output where it is not text, which its words cannot show.
    pub fn files(&self, key: &Key) -> Vec<Held<'a>> {
        let Key::Node(id) = key else {
            return Vec::new();
        };
        let Some(entry) = self.nodes.get(id) else {
            return Vec::new();
        };

        // The node is the mirror's, which outlives these lines.
        let node = entry.node;

        let said: &'a Message = match &node.kind {
            Kind::User(said) => said,
            Kind::Call(called) => match &called.result {
                Some(result) => result,
                None => return Vec::new(),
            },
            _ => return Vec::new(),
        };

        let mut held: Vec<Held<'a>> = said.files.iter().map(Held::File).collect();

        // A call that showed a file holds its output as that file already.
        let output = said
            .result
            .as_ref()
            .and_then(|result| result.value.as_ref());
        let binary = output.filter(|value| value.lines.is_none() && value.bytes > 0);

        if let Some(value) = binary.filter(|_| held.is_empty()) {
            held.push(Held::Output(value));
        }

        held
    }

    /// Whether the owner names this call as the one waiting for the person.
    fn asking(&self, called: &Called) -> bool {
        self.mirror
            .question
            .as_ref()
            .is_some_and(|question| question.call == called.call().id)
    }

    /// Render the recorded node's head without searching its ancestry.
    fn node(&self, id: &Id, width: usize, next: &mut u32) -> Vec<Line> {
        let Some(entry) = self.nodes.get(id) else {
            return Vec::new();
        };

        match &entry.node.kind {
            Kind::User(said) => {
                let (written, along) = parts(said);
                let mut lines = format::words(trimmed(written), width, next);

                // What went with it is its detail: here, how much it is.
                if let Some(along) = along.map(trimmed) {
                    let amount = crate::page::count(along.lines().count(), "line");
                    let note = format!("sent along · {amount}");

                    lines.extend(format::text(&note, Style::Muted, width, next));
                }
                for file in &said.files {
                    let note = format!("attached · {}", file.label());
                    lines.extend(format::text(&note, Style::Muted, width, next));
                }
                lines
            }
            Kind::Text(said) => format::markdown(
                trimmed_markdown(said.content.as_deref().unwrap_or_default()),
                width,
                next,
            ),
            // A thought shows one clipped row of itself, whatever its length.
            Kind::Thought(said) => thought(
                "thought",
                trimmed(said.reasoning.as_deref().unwrap_or_default()),
                said.thought_ms(),
                width,
                next,
            ),
            Kind::Call(called) => calls::head(called, width, next),
            Kind::Turn(_) => Vec::new(),
            // What stands for work, and a request that failed, say what
            // they were in one row of their own.
            Kind::Failure(_) | Kind::Edit(_) | Kind::Withheld(_) | Kind::Work => {
                format::text(&self.statement_of(entry), Style::Muted, width, next)
            }
        }
    }
}

/// A message as a client shows it: what was said without the whitespace
/// standing at either end of it, so a blank line or a run of spaces that a
/// model or a person left at the head or the tail of a message takes no
/// room. What lies between them is kept as the log wrote it — indentation in
/// a fence, a blank line between two paragraphs — and the log is never
/// touched: storage and what the provider is sent keep the exact bytes.
fn trimmed(text: &str) -> &str {
    text.trim()
}

/// The same for a body that says what it is by its first line: the blank
/// lines above it and the whitespace after its last word still go, while the
/// indentation of the first line it does say stays, because a body drawn as it
/// was written — what a tool read back, what a child answered — reads no
/// indentation away. A body of nothing but whitespace is nothing, as an empty
/// one is.
///
/// The lines above are whole lines of whitespace, which is why this cannot be
/// a trim: the spaces of the first line it keeps stand below the fold it drops.
fn trimmed_block(text: &str) -> &str {
    let text = text.trim_end();

    let mut at = 0;
    for line in text.split('\n') {
        if !line.trim().is_empty() {
            return &text[at..];
        }
        at += line.len() + 1;
    }

    ""
}

/// The columns of a first line that markdown reads as no indentation at all:
/// from four it opens an indented code block instead.
const CODE_COLUMNS: usize = 4;

/// The column a tab advances to, counted from the one before it.
const TAB_COLUMNS: usize = 4;

/// How many columns `text` is indented by: the whitespace its first line starts
/// with, a character a column, but a tab advancing to the next tab stop, which
/// is how markdown reads one. A tab is no single character, so three spaces and
/// a tab are four columns and open a code block as four spaces there do.
fn indent_columns(text: &str) -> usize {
    let mut column = 0;

    for ch in text.chars() {
        if !ch.is_whitespace() {
            break;
        }
        column = match ch {
            '\t' => (column / TAB_COLUMNS + 1) * TAB_COLUMNS,
            _ => column + 1,
        };
    }

    column
}

/// The same for a body drawn as markdown: the indentation of its first line
/// stays only where markdown opens a code block with it. Up to three columns
/// stand before a paragraph and go with the rest of the edge, which loses
/// nothing on a page — its markdown reads them away — and keeps the terminal
/// showing what the page shows.
fn trimmed_markdown(text: &str) -> &str {
    let text = trimmed_block(text);

    match indent_columns(text) < CODE_COLUMNS {
        true => text.trim_start(),
        false => text,
    }
}

/// A request that failed, as it stands: what it was, and whether another
/// attempt followed it.
fn failure(tried: &Tried, retried: bool) -> String {
    let mut facts = vec![trimmed(tried.error.as_deref().unwrap_or("UnknownError")).to_owned()];
    if tried.http_status != 0 {
        facts.push(tried.http_status.to_string());
    }
    if retried {
        facts.push("retried".into());
    }
    facts.join(" · ")
}

/// One row of a statement: what it begins with, bounded to the columns a
/// surface with no width of its own is given.
fn bounded(text: &str) -> String {
    let first = text.lines().next().unwrap_or_default();

    Line::new(Style::Muted, first).clip(STATEMENT_MOST).text()
}

/// A time that measured nothing worth showing: an instant appears as no time
/// at all, with only its reserved column left behind.
fn measured_time(ms: Option<u64>) -> Option<String> {
    ms.filter(|ms| *ms >= 100)
        .map(|ms| format::duration(ms, false))
}

/// What a thought says in one row, with its time when one was measured.
fn thought_title(label: &str, text: &str, ms: Option<u64>) -> String {
    let title = title(label, text);

    match measured_time(ms) {
        Some(time) => format!("{title} · {time}"),
        None => title,
    }
}

/// A disclosure says what it is and shows one line of the work itself.
fn thought(
    label: &str,
    text: &str,
    ms: Option<u64>,
    width: usize,
    next: &mut u32,
) -> Vec<Line> {
    timed_row(title(label, text), measured_time(ms), width, next)
}


/// The columns a time needs: the reserved slot at the least, wider where
/// the measured time itself needs it.
fn time_slot(time: Option<&str>) -> usize {
    time.map_or(calls::TIME_SLOT, |time| {
        columns(time).max(calls::TIME_SLOT)
    })
}

/// The room the words of a thought leave its time column, as a call's leave
/// its facts: at most half the row for the time, and the rest for the words.
fn timed_room(width: usize, time_width: usize) -> usize {
    if width < 6 {
        return width;
    }

    width.saturating_sub((width / 2).min(time_width) + 1)
}

/// A row's words clipped to leave its time column, and the right-hand part
/// holding the time when one was measured. The time column is reserved even
/// where no time was measured, so an instant is no reason to widen the words.
fn timed_parts(text: String, time: Option<String>, width: usize) -> (Line, Line) {
    let slot = time_slot(time.as_deref());
    let words = Line::new(Style::Muted, &text).clip(timed_room(width, slot));
    let Some(time) = time else {
        return (words, Line::default());
    };

    let time = format!("{time:>slot$}");
    let used = columns(&words.text());
    let remaining = width.saturating_sub(used);
    let tail = if used == 0 {
        Line::new(Style::Muted, &time).clip(width)
    } else if slot < remaining {
        Line::new(Style::Muted, &" ".repeat(remaining - slot)).and(Style::Muted, time)
    } else if remaining >= 2 {
        let fact = Line::new(Style::Muted, &time).clip(remaining - 1);

        match fact.spans.is_empty() {
            true => Line::default(),
            false => Line::new(Style::Muted, " ").and(Style::Muted, fact.text()),
        }
    } else {
        Line::default()
    };

    (words, tail)
}

/// One row of words with its measured time right-aligned, in the same column
/// a call's time takes.
fn timed_row(text: String, time: Option<String>, width: usize, next: &mut u32) -> Vec<Line> {
    let (mut words, tail) = timed_parts(text, time, width);

    words.spans.extend(tail.spans);

    vec![words.own(format::take(next))]
}

/// Streamed tool call names, or `call` alone before any name arrives.
fn calling(calls: &[String]) -> String {
    let names: Vec<String> = calls
        .iter()
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty())
        .collect();

    if names.is_empty() {
        "call".into()
    } else {
        format!("call · {}", names.join(", "))
    }
}

/// Whether the first line of `text` has ended: the line a thought's head is
/// drawn from is the first one that says anything, and once a line ends under
/// it nothing the stream says can change it again.
fn line_ended(text: &str) -> bool {
    for line in text.split_inclusive('\n') {
        if !line.trim().is_empty() && line.ends_with('\n') {
            return true;
        }
    }

    false
}

/// `label · the first thing it says`, or the label alone.
fn title(label: &str, text: &str) -> String {
    let preview = text.lines().map(str::trim).find(|line| !line.is_empty());

    match preview {
        Some(preview) => format!("{label} · {preview}"),
        None => label.into(),
    }
}

/// A prompt in its two parts: what its sender wrote, and the text of
/// the files sent along with it, when there were any.
fn parts(said: &Message) -> (&str, Option<&str>) {
    let whole = said.content.as_deref().unwrap_or_default();
    let written = Message::written(whole, said.own);

    let along = &whole[written.len()..];
    let along = said.own.map(|_| along.trim_start_matches('\n'));

    (written, along)
}

impl Content<Key> for Lines<'_> {
    type Line = Line;

    /// Whether the block shows work that is not done: its own, or what a
    /// closed group stands for.
    fn moving(&self, key: &Key) -> bool {
        self.active(key)
    }

    /// A block's visible text, clipped or wrapped to the outline's content
    /// width, with the mark of work still going where the block shows it.
    fn head(&self, key: &Key, width: usize, mover: bool) -> Vec<Line> {
        if *key == Key::Thinking {
            let time = measured_time(self.live_thought_ms());
            let (mut words, tail) = timed_parts(self.thinking(), time, width);

            if mover
                && let Some(crown) = self.crown(key, width)
            {
                words = motion::across(&words, crown, self.now_ms, self.phase(key));
            }
            words.spans.extend(tail.spans);

            let mut next = 0;
            return vec![words.own(format::take(&mut next))];
        }

        let mut lines = self.words(key, width);

        // The mark of work still going is a motion across the block's first
        // row: it costs no cell, and the chevron before it stays a chevron.
        // Only the one block of a chain the person sees moving wears it.
        if mover
            && let Some(first) = lines.first_mut()
            && let Some(crown) = self.crown(key, width)
        {
            *first = motion::across(first, crown, self.now_ms, self.phase(key));
        }
        lines
    }

    /// When the row its mark is on next paints something else: the words of
    /// that row are what the light crosses and what it is held at, and a
    /// live thought wakes again when its time reads differently.
    fn turning(&self, key: &Key, width: usize, mover: bool) -> Option<u64> {
        let motion = match mover.then(|| self.crown(key, width)).flatten() {
            None => None,
            Some(crown) => {
                let row = if *key == Key::Thinking {
                    let time = measured_time(self.live_thought_ms());
                    timed_parts(self.thinking(), time, width).0
                } else {
                    self.words(key, width).into_iter().next()?
                };
                motion::turning(&row, crown, self.now_ms, self.phase(key))
            }
        };
        let time = (*key == Key::Thinking)
            .then(|| self.thought_time_due())
            .flatten();

        match (motion, time) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, None) | (None, a) => a,
        }
    }

    /// An unfolded block's detail, retaining the same source and width bound.
    fn body(&self, key: &Key, width: usize) -> Vec<Line> {
        let mut next = 0;
        if *key == Key::Thinking {
            return format::text(
                trimmed(self.shown.of_reasoning(&self.mirror.stream.reasoning)),
                Style::Muted,
                width,
                &mut next,
            );
        }

        let id = match key {
            Key::Node(id) | Key::Footer(id) => id,
            _ => return Vec::new(),
        };
        let Some(entry) = self.nodes.get(id) else {
            return Vec::new();
        };

        match &entry.node.kind {
            Kind::User(said) => {
                let (_, along) = parts(said);

                format::text(
                    trimmed(along.unwrap_or_default()),
                    Style::Muted,
                    width,
                    &mut next,
                )
            }
            Kind::Thought(said) => format::text(
                trimmed(said.reasoning.as_deref().unwrap_or_default()),
                Style::Muted,
                width,
                &mut next,
            ),
            Kind::Call(called) => calls::body(called, width, &mut next),
            Kind::Failure(tried) => format::text(
                trimmed(tried.detail.as_deref().unwrap_or_default()),
                Style::Muted,
                width,
                &mut next,
            ),
            Kind::Edit(edited) => format::markdown(
                trimmed(edited.summary().unwrap_or_default()),
                width,
                &mut next,
            ),
            Kind::Withheld(refused) => {
                format::text(&format::refused(refused), Style::Muted, width, &mut next)
            }
            Kind::Turn(turn) if matches!(key, Key::Footer(_)) => {
                let End::Done(done) = &turn.end else {
                    return Vec::new();
                };
                format::ledger(turn, done, self.env, width, &mut next)
            }
            _ => Vec::new(),
        }
    }
}
