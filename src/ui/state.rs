//! Pure UI state: the prompt, `:` commands, and the rows a turn adds to the
//! transcript. Nothing here touches the terminal.
mod ask;
mod transcript;

use super::{
    command::{self, Command, entries, parse, usages},
    input::{Code, Input, Key, Mouse},
    line::{Line, Style, clip, layout, plural, safe, tokens},
    markdown,
    pick::{Item, Kind, Pick},
    prompt::{INPUT_LIMIT, Prompt, clean},
    snippet::{self, Found},
    width::columns,
};
#[cfg(test)]
use crate::turn::Request;
use crate::{
    clock::Clock,
    conversation::{self, Message, Role, Tool},
    error::{Error, Fact, Result},
    keys::{Bindings, Bound},
    policy::Approval,
    session::{History, Outcome, Record},
    turn::Event,
    usage::{Rate, UsageTotal},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

/// The finished call rows a click can open the output of, kept most recent
/// last: a session's whole history needs no row here, the transcript shows
/// only what the view holds.
const OUTPUTS: usize = 512;
/// The rows one block of calls keeps before it folds on its own: a turn's
/// calls are a few hundred rows at most, and the block is held twice, once in
/// the transcript and once for the row it folds into.
const BLOCK: usize = 256;
/// Shown where a compaction prompt went; the summary follows.
const COMPACTING: &str = "compaction: the reply is the summary";
/// Shown where a resume prompt went, after a compaction cut a turn.
const RESUMING: &str = "resumed after the compaction";
/// The logo, six rows of art drawn two rows to a cell with half blocks: `#`
/// is foreground and `.` background.
///
/// ```text
/// .....#.....#
/// ....##....##
/// ...###...###
/// ..####..####
/// .#####.#####
/// ############
/// ```
const LOGO: [&str; 3] = ["    ▄█    ▄█", "  ▄███  ▄███", "▄█████▄█████"];
/// The cells the logo takes, and the space between it and the facts.
const LOGO_WIDTH: usize = 12;
const LOGO_GAP: usize = 2;
/// The cells the banner keeps clear at each side of the screen.
const BANNER_SIDE: usize = 2;
/// What a screen needs before the big banner leaves the conversation room:
/// its three rows, the blank rows over and under them, the input's rows, and
/// some of the conversation.
const BANNER_MIN_HEIGHT: usize = 13;
/// The narrowest a `/help` description gets beside the name it belongs to.
const HELP_DESCRIPTION: usize = 20;
/// The widest the names of `/help` take, so what they do keeps the room.
const HELP_NAME: usize = 26;

/// What the terminal side must do after a key.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Send(String),
    /// Interrupt this run and immediately send its queued prompts.
    SendNow,
    Run(Command),
    /// List the choices for `:NAME`'s argument, filtered by the text.
    Pick(&'static str, String),
    /// The user said yes to the command's cost.
    Confirmed(Command),
    /// Edit the prompt in `$VISUAL` or `$EDITOR`.
    Edit,
    /// Show the file a finished call wrote: `View` names it as the session
    /// stored it.
    View(String),
    /// Show the transcript again: a block of calls the reader folded or
    /// opened no longer reads the way the log alone would.
    Relay,
    /// Replace the `$` word from this start to the cursor with the snippet
    /// at this path, in at most this many bytes.
    Snippet(usize, PathBuf, usize, bool),
    /// Answer only the displayed authority question; stale answers never retry.
    Answer {
        run: u64,
        id: u64,
        choice: Approval,
    },
    Cancel,
    Quit,
}

/// What a click on a row of the frame does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// The row that says a scroll is in effect: back to the newest row.
    Latest,
    /// The session's name in the bottom rule: the list of sessions.
    Session,
    /// A hint of the question that waits: answered as that key would.
    Answer(bool),
    /// A count of the rows the prompt hides: the cursor to the prompt's
    /// start or its end.
    Jump(bool),
    /// The turn's phase in the top rule: cancel the turn.
    Cancel,
    /// A row of the open list: choose it, and twice, take it.
    Pick(usize),
}

/// A drag over the cells no click acts on: from the one it held down to the
/// one it let go on, each a row and a column counted from the frame's top
/// left corner. The rows between them are the reader's to copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: (usize, usize),
    pub end: (usize, usize),
}
impl Selection {
    /// The two cells from the top of the frame down: a drag upward or to the
    /// left covers the same cells as the one that made it.
    pub fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        match self.start <= self.end {
            true => (self.start, self.end),
            false => (self.end, self.start),
        }
    }
}

/// One clickable span of a frame row: from `start`, before `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hit {
    start: usize,
    end: usize,
    click: Click,
}

/// The rows pinned under the transcript, the cursor's place in them, and what
/// a click on each row does.
pub struct Pinned {
    pub rows: Vec<Line>,
    pub row: usize,
    pub column: usize,
    /// One entry per row of `rows`, in the same order.
    hits: Vec<Vec<Hit>>,
}

/// A count as a rule says it: `↑ 3 more`, or `↑ 3` when the row is tight.
fn count_label(glyph: char, count: usize, more: bool) -> String {
    match more {
        true => format!(" {glyph} {count} more "),
        false => format!(" {glyph} {count} "),
    }
}

/// The column span `needle` takes in `row`, when the row shows it.
fn span(row: &Line, needle: &str) -> Option<(usize, usize)> {
    let text = row.text();
    let at = text.find(needle)?;
    let start = columns(&text[..at]);
    Some((start, start + columns(needle)))
}

/// The keys a waiting question offers, and what clicking each does.
fn answers(row: &Line) -> Vec<Hit> {
    let mut hits = Vec::new();
    for (text, yes) in [
        ("y runs it once", true),
        ("y goes ahead", true),
        ("n declines", false),
        ("n or esc", false),
    ] {
        if let Some((start, end)) = span(row, text) {
            hits.push(Hit {
                start,
                end,
                click: Click::Answer(yes),
            });
        }
    }
    hits
}

/// Only observed model requests show a phase; a busy turn alone does not. A
/// call the request made names it `tooling`, or `agenting` while one of them
/// waits on a child.
#[derive(Clone, Copy)]
enum ModelActivity {
    Requested,
    Generating,
}

/// Profile facts shown; set from the configuration.
#[derive(Clone, Default)]
pub struct Meta {
    /// The session's own name, shown first in the status line.
    pub name: Option<String>,
    /// Profile, model, and effort.
    pub head: String,
    /// The tokens that trigger compaction: the last response's tokens
    /// are shown against this, not against the model's window.
    pub compact_at: Option<u64>,
    pub http: bool,
    /// `$name` snippet dirs and files, in order; empty lists no names.
    pub snippets: Vec<PathBuf>,
    /// The working directory: where `$./` paths start.
    pub cwd: PathBuf,
    /// `$HOME`, for `$~/` paths; `None` leaves them unset.
    pub home: Option<PathBuf>,
    /// Whether each call's line shows the model's description instead of
    /// the command.
    pub described: bool,
    /// The profile gives rates, so a price is shown: the status line and a
    /// turn's end carry no cost when it gives none.
    pub cost: bool,
    /// An approval rings the bell and posts a notification.
    pub notify: bool,
    /// The session's id as the startup line shows it, for a notification
    /// when it has no name.
    pub id: String,
    /// The launcher the session's commands run through, as its banner
    /// shows it: the program and its arguments, shell-quoted.
    pub environment: String,
    /// The UI runs inside tmux, so a notification goes through it.
    pub tmux: bool,
}

/// An approval key counts only after this long without other input, so
/// typing that was meant for the prompt cannot answer.
const GUARD: Duration = Duration::from_millis(400);

/// An authority target with escaped display text, layout and input guard.
/// The strip above the prompt carries it; closing this view neither answers
/// nor cancels accepted work.
struct Ask {
    question: crate::runtime::Question,
    ready: Instant,
}

/// A command that costs something, asked about before it runs.
#[derive(Debug, PartialEq, Eq)]
pub struct Confirm {
    pub question: String,
    pub command: Command,
}
/// A tool call waiting for its result, since it was asked for.
struct Call {
    id: String,
    /// The model's one sentence, shown in place of the command when
    /// descriptions are on; empty when the model gave none.
    description: String,
    command: String,
    /// The saved output it reads as stdin, and the name its own gets.
    input: Option<String>,
    output: Option<String>,
    /// Stdout is a file for the model.
    view: bool,
    /// The tool: `shell`; `mcp`, whose `command` is its server, tool, and
    /// arguments; or `agent`, whose `command` is the call in a line.
    tool: &'static str,
    since: Instant,
}

/// The calls and the thinking between them printed since the last row the
/// user can read: they fold into one row when one arrives, a row a click
/// opens again.
#[derive(Default)]
struct Group {
    /// The first call's id: with the count and the label, what the row the
    /// block folds into is keyed by.
    first: String,
    /// The calls, not the thinking rows: a block without one has nothing to
    /// fold.
    calls: usize,
    /// The rows the block printed, as they were printed.
    rows: Vec<Line>,
    /// How many of them the terminal already shows.
    printed: usize,
    /// What the calls took, as their results timed them.
    elapsed: Duration,
    /// The last thing the block ran: the model's description or the command.
    label: String,
    /// A call failed, an exit code or an edit the user cannot see folded away.
    attention: bool,
}

/// What a block of calls is keyed by: its first call, its count and the last
/// thing it ran, so two blocks are one only when they read the same.
fn key(group: &Group) -> String {
    format!("{}:{}:{}", group.first, group.calls, group.label)
}

/// The `/` commands, each as a choice in their list.
fn command_items() -> Vec<Item> {
    entries()
        .map(|(name, usage, what)| Item {
            value: name.into(),
            label: usage.into(),
            detail: what.into(),
            current: false,
            ..Item::default()
        })
        .collect()
}

/// The turn a run of records leaves running: the newest `Started` with no
/// `Done` after it, as the record's own clock timed it.
fn started<'a>(records: impl Iterator<Item = &'a Record>) -> Option<u64> {
    let mut running = None;
    for record in records {
        match record {
            Record::Started { at_ms } => running = Some(*at_ms),
            Record::Done { .. } => running = None,
            _ => {}
        }
    }
    running
}

/// The kind of the last row added to the transcript: a user message, the
/// reply text after it, and a block of calls are set apart from each other by
/// one blank line.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    User,
    Text,
    Call,
}

#[derive(Default)]
pub struct State {
    pub width: usize,
    pub height: usize,
    pub prompt: Prompt,
    pub message: String,
    /// Set while a turn runs, since `since`.
    pub activity: Option<&'static str>,
    model_activity: Option<ModelActivity>,
    pub since: Option<Instant>,
    /// A turn another view of the session started and did not end: it shows
    /// as running here until a `Done`, or `busy`, says it is not.
    pub following: bool,
    /// The calls waiting for an answer, the session's own and its
    /// children's, in the order they came; the first is shown.
    asking: VecDeque<Ask>,
    /// The list open under the prompt, if any.
    pick: Option<Pick>,
    /// The question a costly command waits on, if any.
    confirm: Option<Confirm>,
    /// What each key does, from config.
    pub keys: Bindings,
    /// Rows the transcript is scrolled back from its newest one, clamped by
    /// the terminal against the rows it holds.
    pub scroll: usize,
    /// How far `scroll` can go before the newest row fills the screen: the
    /// terminal's own count, kept so a wheel notch cannot pass the oldest row.
    pub scroll_max: usize,
    /// The last key press, which did nothing, and when: a second press of
    /// the same key soon after acts as `twice` entries say.
    armed: Option<(Key, Instant)>,
    pub usage: UsageTotal,
    /// What the session's children spent, and theirs, as last read.
    pub children: UsageTotal,
    /// Live/idle descendants of the selected session, not historical parents.
    pub agents: Vec<(String, bool)>,
    /// What the running or last turn used.
    turn: UsageTotal,
    pub meta: Meta,
    /// Prompts sent while the turn runs, waiting for its next pause.
    pending: Vec<String>,
    /// The cell and moment of the last click, for the one that takes a list's
    /// choice: a second click on the same cell, soon after.
    clicked: Option<(Instant, usize, usize)>,
    /// The cells a drag holds, when it began on a row no click acts on: what
    /// the frame shows reversed, and what a release copies.
    pub selection: Option<Selection>,
    /// Each finished call's row, as the transcript shows it, and the file its
    /// output went to: a click on the row opens that file.
    outputs: BTreeMap<String, String>,
    /// The block of calls since the last row the user can read, while it is
    /// open: what a row arriving now folds into one row.
    group: Option<Group>,
    /// How many rows the terminal takes back before the next draw: the ones
    /// the folded block showed.
    retract: usize,
    /// The blocks the reader opened, by the key of the call they began with.
    opened: BTreeSet<String>,
    /// The row each block folds into, by its text, either way it reads: a
    /// click on it folds the block again.
    folds: BTreeMap<String, String>,
    out: Vec<Line>,
    /// The rows a view opens with, above every row the transcript fold
    /// builds: the banner, and the blank row that sets it apart.
    head: Vec<Line>,
    /// The next draw replaces the screen: the transcript was replayed after
    /// an edit or a session switch, so rows it dropped must leave the screen.
    repaint: bool,
    /// Rows went to the transcript; the next turn is set apart from them.
    printed: bool,
    /// The kind of the last row, kept as rows print, so a call block and
    /// the reply text around it never touch.
    last: Option<Row>,
    stream: String,
    /// The reply text streamed since its message record began, as shown. The
    /// record completes it when the stream lost its end: a line that never
    /// landed, a reader that joined as the turn closed.
    streamed_text: String,
    /// The streamed block has text, and a blank line waits for more.
    begun: bool,
    blank: bool,
    stream_style: Style,
    /// The Markdown blocks the streamed text left open.
    blocks: markdown::Blocks,
    streamed: bool,
    /// Stored messages are being shown again; the whole trace goes out once.
    replaying: bool,
    calls: Vec<Call>,
    /// A compaction runs inside the turn.
    compacting: bool,
    /// Replies whose thinking the last request left out.
    unsent: usize,
    /// Times the turn and its calls.
    clock: Clock,
    /// Bytes for the terminal itself, written before the next frame.
    notification: String,
}

/// `text` in rows of at most `width` columns, each cut after the last space
/// that fits; a word wider than a row keeps a row of its own, to be cut where
/// the row fills.
fn words(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    for word in text.split(' ') {
        let size = columns(word);
        let row = rows.last_mut().unwrap();
        if used > 0 && used + 1 + size > width {
            rows.push(word.to_owned());
            used = size;
        } else {
            if used > 0 {
                row.push(' ');
                used += 1;
            }
            row.push_str(word);
            used += size;
        }
    }
    rows
}

/// `45/s`, tokens per second, when known; `~` when measured.
fn rate(rate: Rate) -> Option<String> {
    let speed = rate.per_second()?;
    let about = if rate.measured { "~" } else { "" };
    Some(match speed {
        ..10.0 => format!("{about}{speed:.1}/s"),
        _ => format!("{about}{}/s", tokens(speed.round() as u64)),
    })
}
/// `12s`, or `12.3s` with `tenths`; `1m15s` from a minute; `1h02m05s` from an
/// hour. Cut, not rounded, so a running clock never shows `60.0s`.
pub(super) fn duration(elapsed: Duration, tenths: bool) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 if tenths => format!("{secs}.{}s", elapsed.subsec_millis() / 100),
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m{:02}s", secs / 3600, secs / 60 % 60, secs % 60),
    }
}

/// How soon a second press of a key must come to act as `twice`.
const TWICE: std::time::Duration = std::time::Duration::from_millis(1000);
/// Rows one notch of the wheel moves the transcript.
const WHEEL: usize = 3;
/// The spinner's frames (cli-spinners `dots10`). Each one stands for `SPIN` of a turn's time.
pub(super) const FRAMES: [char; 7] = ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠'];
const SPIN: Duration = Duration::from_millis(80);

/// The spinner's frame once a turn has run `elapsed`.
fn frame(elapsed: Duration) -> char {
    let step = elapsed.as_millis() / SPIN.as_millis();
    FRAMES[step as usize % FRAMES.len()]
}

impl State {
    pub fn new(meta: Meta, clock: Clock) -> Self {
        Self {
            width: 80,
            height: 24,
            meta,
            clock,
            ..Self::default()
        }
    }
    /// The bell and notification to write before the next frame, once.
    pub fn take_notification(&mut self) -> String {
        std::mem::take(&mut self.notification)
    }
    /// Rows for the transcript, once.
    pub fn take(&mut self) -> Vec<Line> {
        self.printed |= !self.out.is_empty();
        // A block's rows are the newest in `out`: everything still here goes
        // to the terminal, so folding the block takes all of it back there.
        if let Some(group) = &mut self.group {
            group.printed = group.rows.len();
        }
        std::mem::take(&mut self.out)
    }
    /// The rows the terminal takes back before the next draw, once: a block
    /// of calls folded into one row, which takes their place.
    pub(super) fn take_retract(&mut self) -> usize {
        std::mem::take(&mut self.retract)
    }
    /// Whether the next draw replaces the screen, once.
    pub(super) fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }
    /// Ask the next draw to replace the screen, keeping what is in `out`.
    pub(super) fn repaint(&mut self) {
        self.repaint = true;
        self.scroll = 0;
    }
    /// Start a transcript again: no old rows, no spacing carried from the
    /// turn they showed.
    fn reset_transcript(&mut self) {
        self.out.clear();
        self.printed = false;
        self.last = None;
        self.group = None;
        self.retract = 0;
        self.folds.clear();
        self.stream.clear();
        self.streamed_text.clear();
        self.stream_style = Style::Plain;
        self.blocks = markdown::Blocks::default();
        self.begun = false;
        self.blank = false;
        self.streamed = false;
    }
    /// One blank line before a turn, unless it is the first thing shown or
    /// the row above it is blank already.
    fn gap(&mut self) {
        let blank = self.out.last().is_some_and(|line| line.0.is_empty());
        if !blank && (self.printed || !self.out.is_empty()) {
            self.row(Line(Vec::new()));
        }
    }
    /// The rows that open a session: a logo with the program and version, the
    /// session and its launcher beside it when the screen has room, inset two
    /// cells at each side and set off by a blank row over and under it; else
    /// the same facts on one row after the name's own glyphs, with the one
    /// blank row that sets the transcript apart.
    pub(super) fn banner(&mut self) {
        self.head = match self.big_banner() {
            Some(rows) => {
                let mut head = vec![Line(Vec::new())];
                head.extend(rows);
                head
            }
            None => vec![self.small_banner()],
        };
        self.head.push(Line(Vec::new()));
    }
    /// The facts the banner shows, one to a row: the program and its version,
    /// the session's name and id, and the launcher its commands run through.
    fn facts(&self) -> [Line; 3] {
        let title = Line(vec![
            (Style::Plain, safe(crate::TITLE)),
            (Style::Secondary, format!(" v{}", crate::VERSION)),
        ]);
        let mut session = vec![(Style::Secondary, "session ".to_owned())];
        match &self.meta.name {
            Some(name) => {
                session.push((Style::Plain, safe(name)));
                session.push((Style::Secondary, " \u{b7} ".to_owned()));
                session.push((Style::Secondary, safe(&self.meta.id)));
            }
            None => session.push((Style::Secondary, safe(&self.meta.id))),
        }
        let environment = Line(vec![(
            Style::Secondary,
            safe(&format!("environment {}", self.meta.environment)),
        )]);
        [title, Line(session), environment]
    }
    /// The banner when the screen fits it: three rows holding the logo's
    /// pixels beside the facts, inset two cells from each side. The logo is
    /// twelve cells wide, and every fact has to fit beside it with that
    /// margin too.
    fn big_banner(&self) -> Option<Vec<Line>> {
        let facts = self.facts();
        let widest = (facts.iter())
            .map(|line| columns(&line.text()))
            .max()
            .unwrap_or(0);
        let fits = self.width >= BANNER_SIDE * 2 + LOGO_WIDTH + LOGO_GAP + widest
            && self.height >= BANNER_MIN_HEIGHT;
        if !fits {
            return None;
        }
        let mut rows = Vec::with_capacity(LOGO.len());
        for (art, facts) in LOGO.iter().zip(facts) {
            let mut parts = vec![
                (Style::Plain, " ".repeat(BANNER_SIDE)),
                (Style::Plain, (*art).to_owned()),
                (Style::Secondary, " ".repeat(LOGO_GAP)),
            ];
            parts.extend(facts.0);
            rows.push(Line(parts));
        }
        Some(rows)
    }
    /// The banner a screen too small for the big one shows: the name with its
    /// glyphs, then the same facts, all on one row at the left edge.
    fn small_banner(&self) -> Line {
        let mut parts = vec![(Style::Plain, safe(crate::NAME))];
        if let Some(name) = &self.meta.name {
            parts.push((Style::Secondary, safe(name)));
        }
        parts.push((Style::Secondary, safe(&self.meta.id)));
        if !self.meta.environment.is_empty() {
            parts.push((
                Style::Secondary,
                safe(&format!("environment {}", self.meta.environment)),
            ));
        }
        Line::parts(parts)
    }
    /// The rows above the transcript: the banner, and the blank row under it.
    pub fn head(&self) -> &[Line] {
        &self.head
    }
    pub fn note(&mut self, text: &str) {
        for line in text.split('\n') {
            self.row(Line::new(Style::Secondary, line));
        }
    }
    /// A row that is neither call nor text: a note, a prompt, a turn's end.
    /// The next call row is not set apart from it, and the block of calls
    /// above it is one the user can now read: it folds.
    fn row(&mut self, line: Line) {
        self.close_group();
        self.last = None;
        self.out.push(line);
    }
    /// A transcript block. One blank line separates unlike blocks; rows in
    /// one block stay together.
    fn block_row(&mut self, kind: Row, line: Line) {
        if kind != Row::Call {
            self.close_group();
        }
        if self.last.replace(kind).is_some_and(|last| last != kind) {
            self.out.push(Line(Vec::new()));
        }
        self.out.push(line);
    }
    /// One row of a block of calls: the block the rows since the last row
    /// the user can read fold into when one arrives.
    fn call_row(&mut self, call: &Call, line: Line, elapsed: Option<u64>, attention: bool) {
        let label = self.label(call);
        let group = self.open_block(Some(&call.id));
        group.calls += 1;
        group.rows.push(line.clone());
        group.attention |= attention;
        group.elapsed += Duration::from_millis(elapsed.unwrap_or(0));
        if !label.is_empty() {
            group.label = label;
        }
        self.block_row(Row::Call, line);
    }
    /// A row of the model's thinking between calls: part of the same block,
    /// which is why it costs no room once the block folds.
    fn think_row(&mut self, line: Line) {
        self.open_block(None).rows.push(line.clone());
        self.block_row(Row::Call, line);
    }
    /// The block the next row of calls belongs to, opened with a call's id
    /// when it has none yet. A block keeps `BLOCK` rows at most: what it
    /// holds so far folds before the next row joins it.
    fn open_block(&mut self, key: Option<&str>) -> &mut Group {
        if self
            .group
            .as_ref()
            .is_some_and(|group| group.rows.len() >= BLOCK)
        {
            self.close_group();
        }
        let group = self.group.get_or_insert_with(Group::default);
        if group.first.is_empty() {
            group.first = key.unwrap_or_default().to_owned();
        }
        group
    }
    /// The block of calls ends: a row the user can read follows it, so the
    /// rows it printed fold into the one row that opens it. The terminal
    /// takes back the rows it already shows, and the rest leave `out` here.
    fn close_group(&mut self) {
        let Some(group) = self.group.take() else {
            return;
        };
        // Thinking alone folds into nothing: its rows stand as they printed.
        if group.calls == 0 {
            return;
        }
        let buffered = (group.rows.len() - group.printed).min(self.out.len());
        self.out.truncate(self.out.len() - buffered);
        self.retract += group.rows.len() - buffered;
        let key = key(&group);
        // A click on the row either way it reads folds the block again, so a
        // block reopened by a replay keeps the click it had.
        for opened in [false, true] {
            let line = self.header(&group, opened);
            if self.folds.len() >= OUTPUTS {
                self.folds.clear();
            }
            self.folds.insert(line.text(), key.clone());
        }
        let opened = self.opened.contains(&key);
        let line = self.header(&group, opened);
        self.out.push(line);
        if opened {
            self.out.extend(group.rows);
        }
        self.last = Some(Row::Call);
    }
    /// What a block of calls folds into: how many it made, what they took, the
    /// last thing they ran, and the arrow a click turns. A call that failed
    /// stays in the accent, so folding never hides it.
    fn header(&self, group: &Group, opened: bool) -> Line {
        let attention = match group.attention {
            true => Style::Accent,
            false => Style::Plain,
        };
        let count = match group.attention {
            true => Style::Accent,
            false => Style::Secondary,
        };
        let mut parts = vec![
            (attention, if opened { "▾ " } else { "▸ " }.to_owned()),
            (count, plural(group.calls, "call")),
        ];
        if group.elapsed > Duration::ZERO {
            parts.push((Style::Secondary, duration(group.elapsed, true)));
        }
        if !group.label.is_empty() {
            parts.push((Style::Secondary, safe(&group.label)));
        }
        let mut line = Line(Vec::new());
        for (index, (style, text)) in parts.into_iter().enumerate() {
            if index > 1 {
                line.0.push((Style::Secondary, " · ".into()));
            }
            line.0.push((style, text));
        }
        line.clip(self.limit())
    }
    /// What `/help` shows: the keys, then the commands, in two columns where
    /// the screen has the room, and what a row does under its name where it
    /// has not. Two spaces part the columns, as in the help text they come
    /// from, and a description breaks at a space, never inside a word.
    pub fn help(&mut self) {
        let room = self.limit();
        let mut headings = command::headings();
        let named = |rows: Vec<(&'static str, &'static str)>| -> Vec<(String, &'static str)> {
            (rows.into_iter())
                .map(|(name, what)| (format!("/{name}"), what))
                .collect()
        };
        let listed = |rows: Vec<(&'static str, &'static str)>| -> Vec<(String, &'static str)> {
            (rows.into_iter())
                .map(|(name, what)| (name.to_owned(), what))
                .collect()
        };
        for (heading, rows) in [
            (
                headings.next().unwrap_or("keys"),
                listed(command::keys().collect()),
            ),
            (
                headings.next().unwrap_or("commands"),
                named(
                    (command::entries())
                        .map(|(_, usage, what)| (usage, what))
                        .collect(),
                ),
            ),
        ] {
            if self.out.last().is_some() {
                self.row(Line(Vec::new()));
            }
            self.row(Line::new(Style::Accent, heading));
            let roomy = room.saturating_sub(2 + HELP_DESCRIPTION).max(4);
            let column = (rows
                .iter()
                .map(|(name, _)| columns(name))
                .max()
                .unwrap_or(0))
            .min(HELP_NAME)
            .clamp(4, roomy);
            for (name, what) in rows {
                // No room beside the name: what it does goes under it.
                let (lead, hang) =
                    if columns(&name) > column || room < column + 2 + HELP_DESCRIPTION {
                        self.row(Line::new(Style::Plain, &name));
                        ("  ".to_owned(), "  ".to_owned())
                    } else {
                        let lead = format!("{name:<column$}  ");
                        let hang = " ".repeat(columns(&lead));
                        (lead, hang)
                    };
                let width = room.saturating_sub(columns(&lead)).max(HELP_DESCRIPTION);
                let mut lead = lead;
                for row in words(what, width) {
                    // A word wider than the row is cut where the row fills.
                    for piece in Line::new(Style::Secondary, &row).wrap(width) {
                        let mut line = Line::raw(Style::Plain, std::mem::take(&mut lead));
                        line.0.extend(piece.0);
                        self.row(line);
                        lead.clone_from(&hang);
                    }
                }
            }
        }
    }
    /// A failure: its name on the status line and, when facts locate its
    /// cause, the whole of it in a note.
    pub fn fail(&mut self, error: &Error) {
        self.message = error.name().into();
        if !error.facts().is_empty() {
            self.note(&error.to_string());
        }
    }
    /// A line that needs attention.
    fn alert(&mut self, text: &str) {
        self.row(Line::new(Style::Accent, text));
    }
    fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }
    /// Rows one page of the transcript moves: half the screen.
    fn page(&self) -> usize {
        (self.height / 2).max(1)
    }
    /// The row above the input: three rule cells, the turn's phase when a
    /// request is out, then rules to the end.
    pub(super) fn top_rule(&self) -> Line {
        self.top_rule_until(self.limit())
    }
    /// `top_rule`, with the phase stopping before `until`, the column the
    /// prompt's count takes: the count keeps the row's middle.
    fn top_rule_until(&self, until: usize) -> Line {
        let width = self.limit();
        let mut text = String::from("───");
        if let Some(phase) = self.phase() {
            // One rule cell stays at the end, so the row still reads as one.
            let room = until.saturating_sub(columns(&text) + 2);
            // A narrow row gives up the word first, then the clock, and
            // keeps the spinner as long as it has a cell: no form is ever cut
            // in half.
            let phase = [Some(phase), self.timed(), self.spinner()]
                .into_iter()
                .flatten()
                .find(|phase| columns(phase) <= room)
                .unwrap_or_default();
            if !phase.is_empty() {
                text.push(' ');
                text.push_str(&phase);
                text.push(' ');
            }
        }
        while columns(&text) < width {
            text.push('─');
        }
        Line::raw(Style::Accent, text)
    }
    /// Whether the counts may say `more`: the row has to hold it beside the
    /// session's name. Both rules decide together, so the two counts stay in
    /// one column, and a row too tight for the word says the number alone.
    fn fits_more(&self, above: usize, below: usize) -> bool {
        let width = self.limit();
        let name = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        let badge = clip(&format!(" {} ", safe(name)), width.saturating_sub(4).max(1));
        let span = [above, below]
            .into_iter()
            .map(|count| columns(&count_label('\u{2191}', count, true)))
            .max()
            .unwrap_or_default();
        let at = width.saturating_sub(span) / 2;
        width.saturating_sub(at + span + 4) >= columns(&badge)
    }
    /// The top rule, with the prompt's hidden rows counted on the middle of
    /// the row: the count is centred on the whole line, the phase giving way
    /// to it, so it lines up with the count under the input.
    fn top_rule_counted(&self, above: usize, more: bool) -> Line {
        let width = self.limit();
        if above == 0 {
            return self.top_rule();
        }
        // A space on each side keeps the count clear of the rule cells. A
        // label the row cannot hold whole is not drawn, so what a click finds
        // is always what the row says.
        let label = count_label('\u{2191}', above, more);
        let span = columns(&label);
        if span > width {
            return self.top_rule();
        }
        let at = (width - span) / 2;
        // The phase stops a rule cell short of the count.
        let rule = self.top_rule_until(at.saturating_sub(1));
        let cells: Vec<char> = rule.text().chars().collect();
        if at + span > cells.len() {
            return self.top_rule();
        }
        let mut text: String = cells[..at].iter().collect();
        text.push_str(&label);
        text.extend(cells[at + span..].iter());
        Line::raw(Style::Accent, text)
    }
    /// The bottom rule, with the prompt's rows out of sight under the input
    /// counted on the middle of the row: the count is centred on the whole
    /// line, the session's name giving way to it, so it lines up with the
    /// count above the input.
    fn bottom_rule_counted(&self, below: usize, more: bool) -> Line {
        let line = self.bottom_rule();
        if below == 0 {
            return line;
        }
        let width = self.limit();
        let label = count_label('\u{2193}', below, more);
        let span = columns(&label);
        if span > width {
            return line;
        }
        let at = width.saturating_sub(span) / 2;
        // The name takes what the count leaves, and no count is drawn unless
        // it leaves the name its cells: the long count only when the whole
        // name fits beside it.
        let name = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        let room = width.saturating_sub(at + span + 4);
        let badge = clip(&format!(" {} ", safe(name)), room);
        let rules = width.saturating_sub(columns(&badge) + 3);
        let text = format!(
            "{}{}{}",
            "\u{2500}".repeat(at),
            label,
            "\u{2500}".repeat(rules - at - span)
        );
        Line::raw(Style::Accent, text)
            .and(Style::Name, badge)
            .and(Style::Accent, "\u{2500}".repeat(3))
    }
    /// The row under the input: the session's name, or its id, at the end.
    pub(super) fn bottom_rule(&self) -> Line {
        let width = self.limit();
        let name = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        let badge = format!(" {} ", safe(name));
        let badge = clip(&badge, width.saturating_sub(4).max(1));
        let rules = width.saturating_sub(columns(&badge) + 3);
        Line::raw(Style::Accent, "─".repeat(rules))
            .and(Style::Name, badge)
            .and(Style::Accent, "─".repeat(3))
    }

    /// Pasted text, or `None` for a paste too long to keep.
    pub fn paste(&mut self, text: Option<&str>) {
        if self.confirm.is_some() {
            return;
        }
        self.armed = None;
        let inserted = text.map_or(Err(Error::new("InputLimit")), |text| {
            self.prompt.insert(text)
        });
        if let Err(error) = inserted {
            self.fail(&error);
        }
        if self.pick.is_some() {
            self.refilter();
        }
    }
    /// The session dropped `count` prompts; the first of them returns to the
    /// prompt. A draft there moves to prompt history.
    pub fn rewound(&mut self, count: usize, prompt: String) {
        self.prompt.replace(prompt);
        self.usage.last = None;
        let prompts = plural(count, "prompt");
        self.note(&format!("rewound {prompts}; the model no longer sees them"));
    }
    /// `text` in place of the `$` word from `start` to the cursor, or why
    /// there is none.
    pub fn insert(&mut self, start: usize, text: Result<String>) {
        self.message.clear();
        let cursor = self.prompt.cursor;
        if let Err(error) = text.and_then(|text| self.prompt.splice(start, cursor, &text)) {
            self.fail(&error);
        }
    }
    /// Text back from an external editor. One trailing newline is dropped.
    pub fn edited(&mut self, text: String) {
        let text = clean(&text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        self.prompt.set(text.into());
    }

    pub fn key(&mut self, key: Key) -> Action {
        self.message.clear();
        if self.confirm.is_some() {
            return self.confirm_key(key);
        }
        let armed = self
            .armed
            .take()
            .is_some_and(|(pressed, at)| pressed == key && self.clock.since(at) <= TWICE);
        for entry in self.keys.chain(key).to_vec() {
            if entry.twice && !armed {
                continue;
            }
            if let Some(action) = self.apply(entry.bound) {
                return action;
            }
        }
        // Only a successful no-op arms a second press. Edits and history
        // navigation update lists; an ignored key must not reopen one.
        match self.prompt.key(key) {
            Ok(false) => self.armed = Some((key, self.clock.now())),
            Ok(true) if self.pick.is_some() => self.refilter(),
            Ok(true) => self.open_commands(),
            Err(error) => self.fail(&error),
        }
        Action::None
    }
    /// `bound` acts if its condition holds in this state, else `None`.
    fn apply(&mut self, bound: Bound) -> Option<Action> {
        let listed = self.pick.is_some();
        let typed = !self.prompt.text.is_empty();
        let command = self.prompt.text.starts_with('/') && !self.prompt.text.contains('\n');
        let action = match bound {
            Bound::ListClose if listed => {
                self.pick = None;
                Action::None
            }
            Bound::ListUp | Bound::ListDown if listed => {
                let down = bound == Bound::ListDown;
                if let Some(pick) = self.pick.as_mut() {
                    pick.step(down);
                }
                Action::None
            }
            Bound::ListPick
                if self
                    .pick
                    .as_ref()
                    .is_some_and(|pick| pick.chosen().is_some()) =>
            {
                self.take_pick(true)
            }
            Bound::ListFill if listed => self.take_pick(false),
            Bound::PromptSend => {
                let send_now =
                    !listed && self.prompt.text.trim().is_empty() && !self.pending.is_empty();
                self.pick = None;
                if send_now {
                    Action::SendNow
                } else {
                    self.submit()
                }
            }
            Bound::PromptComplete if !listed && command => self.complete(),
            Bound::PromptComplete
                if !listed && snippet::word(&self.prompt.text, self.prompt.cursor).is_some() =>
            {
                self.snippet(true)
            }
            Bound::PromptClear if typed => {
                self.pick = None;
                self.prompt.replace(String::new());
                Action::None
            }
            Bound::AppQuit if !typed => Action::Quit,
            Bound::TurnCancel if self.activity.is_some() => {
                self.pick = None;
                Action::Cancel
            }
            Bound::EditorOpen => {
                self.pick = None;
                Action::Edit
            }
            // Every command over what is typed: the palette fills the prompt
            // and never sends it.
            Bound::PaletteOpen => {
                self.palette();
                Action::None
            }
            Bound::ScrollUp => {
                self.scroll = self.scroll.saturating_add(self.page()).min(self.scroll_max);
                Action::None
            }
            Bound::ScrollDown => {
                self.scroll = self.scroll.saturating_sub(self.page());
                Action::None
            }
            Bound::ScrollLatest if self.scroll > 0 => {
                self.scroll = 0;
                Action::None
            }
            _ => return None,
        };
        Some(action)
    }
    /// A `/` line whose command name is being typed opens the list of the
    /// commands that name matches. No match, or a space, leaves it closed.
    fn open_commands(&mut self) {
        if self.pick.is_some() {
            return;
        }
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        let word = (text.strip_prefix('/'))
            .filter(|_| !text.contains('\n'))
            .and_then(|_| text.get(1..cursor));
        let Some(word) = word.filter(|word| !word.contains(char::is_whitespace)) else {
            return;
        };
        let pick = Pick::new(Kind::Command, "/", command_items(), word);
        if !pick.matches().is_empty() {
            self.pick = Some(pick);
        }
    }
    /// The command palette: every command, filtered by what is typed after
    /// the key, spliced in where the cursor is and never sent (D16).
    fn palette(&mut self) {
        let head = self.prompt.text[..self.prompt.cursor].to_owned();
        // A command line, not a word to finish: the slash comes with it.
        let items = (command_items().into_iter())
            .map(|item| Item {
                value: format!("/{}", item.value),
                ..item
            })
            .collect();
        self.pick = Some(Pick::new(Kind::Palette, &head, items, ""));
    }
    /// Tab on the `$` word before the cursor: one file replaces it; several
    /// open a list when `list`, and no match leaves the word as typed.
    fn snippet(&mut self, list: bool) -> Action {
        let prompt = &self.prompt;
        let Some((start, rest)) = snippet::word(&prompt.text, prompt.cursor) else {
            return Action::None;
        };
        match snippet::complete(rest, &self.meta) {
            Ok(None) => {}
            Err(error) => self.fail(&error),
            Ok(Some(Found::One { path, runs })) => {
                // Room for the replacement: what the prompt has free, plus
                // the word it takes away.
                let free = INPUT_LIMIT.saturating_sub(prompt.text.len());
                return Action::Snippet(start, path, free + (prompt.cursor - start), runs);
            }
            Ok(Some(Found::Many)) if list => {
                let head = prompt.text[..=start].to_owned();
                let names = snippet::names(&self.meta);
                let items = (names.into_iter())
                    .map(|(name, path)| Item {
                        detail: crate::error::home(&path),
                        label: name.clone(),
                        value: name,
                        current: false,
                        ..Item::default()
                    })
                    .collect();
                self.pick = Some(Pick::new(Kind::Snippet, &head, items, rest));
            }
            Ok(Some(Found::Many)) => {}
        }
        Action::None
    }
    /// A key while a costly command waits: y runs it, n or Esc drops it.
    fn confirm_key(&mut self, key: Key) -> Action {
        let plain = !key.control && !key.alt;
        match key.code {
            Code::Char('y') if plain => match self.confirm.take() {
                Some(confirm) => Action::Confirmed(confirm.command),
                None => Action::None,
            },
            Code::Char('n') if plain => {
                self.confirm = None;
                Action::None
            }
            Code::Esc => {
                self.confirm = None;
                Action::None
            }
            Code::Char('c') if key.control => {
                self.confirm = None;
                Action::None
            }
            _ => Action::None,
        }
    }
    /// The word the open list filters by, or `None` once the prompt left it:
    /// the text before it changed, the cursor went before it, or it holds
    /// what its kind cannot.
    fn word(&self) -> Option<&str> {
        let pick = self.pick.as_ref()?;
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        if !text.starts_with(&pick.head) || cursor < pick.start {
            return None;
        }
        let word = &text[pick.start..cursor];
        let spaces = pick.kind == Kind::Argument;
        let bad = |ch: char| ch == '\n' || (!spaces && ch.is_whitespace());
        (!word.contains(bad)).then_some(word)
    }
    /// Filter the open list by the prompt's word, or close it.
    fn refilter(&mut self) {
        match self.word().map(str::to_owned) {
            Some(word) => self.pick.as_mut().unwrap().filter(&word),
            None => self.pick = None,
        }
        if (self.pick.as_ref()).is_some_and(|pick| {
            matches!(pick.kind, Kind::Command | Kind::Palette) && pick.matches().is_empty()
        }) {
            self.pick = None;
        }
    }
    /// Close the list and put its choice in place of the word. `run` sends
    /// the line, or expands the snippet; else a command that takes an
    /// argument gets its space.
    fn take_pick(&mut self, run: bool) -> Action {
        let Some(pick) = self.pick.take() else {
            return Action::None;
        };
        let Some(item) = pick.chosen().cloned() else {
            return Action::None;
        };
        let cursor = self.prompt.cursor;
        if let Err(error) = self.prompt.splice(pick.start, cursor, &item.value) {
            self.fail(&error);
            return Action::None;
        }
        match (pick.kind, run) {
            (Kind::Snippet, true) => self.snippet(false),
            (Kind::Snippet, false) => Action::None,
            // The palette fills the prompt whatever key picked it, and never
            // sends what the model, not the user, chose.
            (Kind::Palette, _) => {
                self.space(&item.value);
                Action::None
            }
            (_, true) => self.submit(),
            (Kind::Command, false) => {
                self.space(&item.value);
                Action::None
            }
            (Kind::Argument, false) => Action::None,
        }
    }
    /// A command that takes an argument gets the space to type it in.
    fn space(&mut self, name: &str) {
        let name = name.strip_prefix('/').unwrap_or(name);
        if usages().any(|(known, arg)| known == name && arg.is_some()) {
            let _ = self.prompt.insert(" ");
        }
    }
    /// Open a list for `/name`'s argument, with the prompt as `/name TEXT`.
    pub fn offer(&mut self, name: &str, text: &str, items: Vec<Item>) {
        let head = format!("/{name} ");
        self.prompt.set(format!("{head}{text}"));
        self.pick = Some(Pick::new(Kind::Argument, &head, items, text));
    }
    /// The open list's rows, the count first, for tests that drive the UI.
    #[cfg(test)]
    pub fn listed(&self) -> Option<Vec<String>> {
        let rows = self.pick.as_ref()?.rows(1000, 1000);
        Some(rows.iter().map(Line::text).collect())
    }
    /// The question a costly command waits on.
    #[cfg(test)]
    pub fn question(&self) -> Option<&str> {
        self.confirm
            .as_ref()
            .map(|confirm| confirm.question.as_str())
    }
    /// Ask before `command` runs: `question` says what it costs.
    pub fn confirm(&mut self, question: String, command: Command) {
        self.pick = None;
        self.confirm = Some(Confirm { question, command });
    }
    /// Send the prompt, or run it as a `:` command.
    fn submit(&mut self) -> Action {
        let text = self.prompt.text.clone();
        if text.trim().is_empty() {
            return Action::None;
        }
        let parsed = match text.strip_prefix('/') {
            Some(line) => parse(line).map(Action::Run),
            None => Ok(Action::Send(text.clone())),
        };
        let action = match parsed {
            Ok(action) => action,
            Err(error) => {
                self.fail(&error);
                return Action::None;
            }
        };
        self.prompt.sent();
        self.prompt.remember(&text);
        self.scroll = 0;
        action
    }
    /// Tab on a `/` line. A command name with one match completes; several
    /// open a list. A command whose argument has choices asks for them.
    fn complete(&mut self) -> Action {
        let line = self.prompt.text.clone();
        let text = line[1..].trim_start();
        let start = line.len() - text.len();
        let name = text.split_whitespace().next().unwrap_or("");
        let rest = text[name.len()..].trim_start();
        if text.len() > name.len() {
            // The argument of a command that has choices for it.
            return match usages().find(|(n, _)| *n == name) {
                Some((name @ ("profile" | "effort" | "session" | "rewind"), _)) => {
                    Action::Pick(name, rest.to_owned())
                }
                _ => Action::None,
            };
        }
        let found: Vec<_> = entries().filter(|(n, _, _)| n.starts_with(name)).collect();
        match found[..] {
            [] => {}
            [(one, _, _)] => {
                let takes = usages().any(|(n, arg)| n == one && arg.is_some());
                let space = if takes { " " } else { "" };
                self.prompt.set(format!("/{one}{space}"));
            }
            _ => {
                self.pick = Some(Pick::new(
                    Kind::Command,
                    &line[..start],
                    command_items(),
                    name,
                ));
            }
        }
        Action::None
    }

    /// A turn starts: set apart, with its own usage.
    pub fn begin(&mut self) {
        self.turn = UsageTotal::default();
        self.gap();
    }
    /// The prompt as the user sees it once sent, in the user's background.
    pub fn user(&mut self, text: &str) {
        self.begin();
        self.lines(text);
    }
    /// The prompt's own lines, each from the left edge.
    fn lines(&mut self, text: &str) {
        for line in text.split('\n') {
            self.block_row(Row::User, Line::raw(Style::User, safe(line)));
        }
    }
    /// A prompt sent while the turn runs: it waits above the prompt until
    /// the turn takes it at its next pause.
    pub fn queued(&mut self, text: &str) {
        self.pending.push(text.into());
    }
    /// Replace queue presentation with the authority's disposition. Draft and
    /// returned-input history are independent and must not be cleared here.
    pub fn pending(&mut self, texts: Vec<String>) {
        self.pending = texts;
    }
    /// The turn took a queued prompt: it enters the conversation here.
    pub fn entered(&mut self, text: &str) {
        if let Some(index) = self.pending.iter().position(|pending| pending == text) {
            self.pending.remove(index);
        }
        self.flush();
        self.gap();
        self.lines(text);
    }
    /// Prompts the turn never took come back to the prompt, above the draft.
    /// The combined editable display keeps its suffix if it cannot fit;
    /// each original prompt and the draft stay whole in bounded Up history.
    pub fn returned(&mut self, texts: Vec<String>) {
        let initial = self.pending.is_empty() && texts.len() == 1;
        self.pending.clear();
        if texts.is_empty() {
            return;
        }
        // The authority bounds returned bytes below prompt history's cap.
        // Keep each full input there even when the combined editable display
        // cannot fit; never make its clipped presentation the sole copy.
        let draft = self.prompt.text.clone();
        self.prompt.remember(&draft);
        for text in &texts {
            self.prompt.remember(text);
        }
        let mut text = texts.join("\n\n");
        if !self.prompt.text.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.prompt.text);
        }
        let cut = text.len() > INPUT_LIMIT;
        let text = crate::text::suffix(&text, INPUT_LIMIT).to_owned();
        self.prompt.set(text);
        if initial {
            self.note("the prompt is back");
        } else {
            self.note(&format!(
                "returned {}",
                plural(texts.len(), "queued prompt")
            ));
        }
        if cut {
            self.message = "InputLimit".into();
            self.note("full returned prompts are in Up history");
        }
    }
    /// The line that ends a turn: how long it took, its tokens, speed, and
    /// cost, and how it failed if it did.
    fn end(&mut self, outcome: Option<Outcome>, error: Option<&str>, ms: u64) {
        let mut parts = vec![duration(Duration::from_millis(ms), true)];
        if self.turn.complete && self.turn.last.is_some() {
            // The provider's own counts. Cached input is a breakdown of the
            // prompt, so it shares the part and appears only once a reply
            // reported one: it makes the byte-for-byte prefix promise visible.
            let mut counts = format!(
                "{} in, {} out",
                tokens(self.turn.prompt),
                tokens(self.turn.completion)
            );
            if self.turn.cached > 0 && self.turn.prompt > 0 {
                let share = (self.turn.cached * 100 + self.turn.prompt / 2) / self.turn.prompt;
                counts += &format!(", {share}% cached");
            }
            parts.push(counts);
            let speeds: Vec<String> = [(self.turn.encode, "enc"), (self.turn.decode, "dec")]
                .into_iter()
                .filter_map(|(speed, name)| rate(speed).map(|rate| format!("{rate} {name}")))
                .collect();
            if !speeds.is_empty() {
                parts.push(speeds.join(", "));
            }
            if self.meta.cost {
                parts.extend(self.turn.cost());
            }
        }
        match (outcome, error) {
            (_, Some("Cancelled")) => parts.insert(0, "cancelled".into()),
            (_, Some(name)) => parts.insert(0, format!("failed: {name}")),
            (Some(Outcome::ApprovalRequired), None) => parts.insert(0, "approval required".into()),
            _ => {}
        }
        let line = Line::parts(parts.iter().map(|part| (Style::Secondary, safe(part))));
        let line = line.clip(self.limit());
        self.row(line);
    }
    /// The turn's thread ended; its `done` record already drew the line.
    /// An error's facts follow it.
    pub fn finished(&mut self, result: &Result<Outcome>) {
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.compacting = false;
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
        // The model stopped, and the user, who may have walked away, is the
        // one up next. An approval still waiting announced itself already.
        if self.meta.notify && self.asking.is_empty() {
            self.notify("turn ended");
        }
        self.asking.clear();
        // Undelivered text is returned by the authority's receipts, not
        // inferred from which live events this view happened to render.
        if let Err(error) = result
            && !error.facts().is_empty()
        {
            self.note(&error.to_string());
        }
        // A provider's refusal, or a stored file gone or changed.
        if let Err(error) = result
            && (error.facts().iter()).any(|f| matches!(f, Fact::Files(_)))
        {
            self.note("the conversation holds files: ctrl-g removes them");
        }
    }
    /// Says when more replies' reasoning is left out of requests than before.
    pub fn unsent(&mut self, count: usize) {
        if count > self.unsent {
            self.flush();
            let replies = match count {
                1 => "1 reply".into(),
                _ => format!("{count} replies"),
            };
            self.note(&format!("thinking from {replies} is no longer sent"));
        }
        self.unsent = count;
    }
    /// Show the newest records of a session as they first showed, and offer
    /// its prompts as history.
    pub fn replay(&mut self, history: &History) {
        self.reset_transcript();
        self.repaint = true;
        self.model_stopped();
        self.banner();
        let running = started(history.tail.iter());
        for message in history.messages.iter().filter(|m| m.typed()) {
            self.prompt
                .remember(message.content.as_deref().unwrap_or(""));
        }
        if history.skipped > 0 {
            let earlier = plural(history.skipped, "earlier message");
            self.note(&format!("{earlier} not shown"));
        }
        self.calls.clear();
        self.replaying = true;
        // A turn cut off at the start has no whole counts.
        self.turn.complete = false;
        for record in &history.tail {
            self.record_event(record.clone());
        }
        self.replaying = false;
        // A turn still running has calls without their results yet; only the
        // end of a turn makes an unanswered call one that may have run.
        if !history.open && running.is_none() {
            self.unanswered();
        }
        self.usage = history.usage.clone();
        match running {
            Some(at_ms) => self.running(at_ms),
            None => self.unfollowed(),
        }
    }
    /// The rows `records` build on a canvas of their own: what a replay of a
    /// log starting at them would show, so a backfill and a replay cannot
    /// drift apart (D19). The canvas keeps no banner and no counts.
    pub fn fold(&self, records: &[Record]) -> Vec<Line> {
        let mut canvas = State {
            width: self.width,
            height: self.height,
            meta: self.meta.clone(),
            clock: self.clock.clone(),
            ..State::default()
        };
        canvas.replaying = true;
        canvas.opened = self.opened.clone();
        for record in records {
            canvas.record_event(record.clone());
        }
        canvas.replaying = false;
        std::mem::take(&mut canvas.out)
    }
    /// Show records another view of the session appended, as a replay
    /// shows them, and offer their prompts as history.
    /// A turn another view of the session runs: shown as running here, timed
    /// from the record's own clock, which the turn wrote.
    fn running(&mut self, at_ms: u64) {
        self.activity = Some(self.working());
        self.since = Some(self.clock.at(at_ms));
        self.following = true;
    }
    /// No turn runs here any more: the `Done` record of one this view
    /// followed or ran came, or the log says nothing holds it.
    pub fn unfollowed(&mut self) {
        if self.since.is_none() {
            return;
        }
        self.following = false;
        self.activity = None;
        self.model_stopped();
        self.since = None;
    }
    /// A stop this view asked for and no runtime it can reach accepted: the
    /// turn it shows running belongs to another lh process, so this view says
    /// which process can stop it instead of claiming to cancel it.
    pub fn cancel_refused(&mut self) {
        if self.following {
            self.note("another lh process runs this turn; this view cannot stop it");
        }
    }
    /// Calls a turn left without a result: it stopped, or another view's
    /// turn ended without running them.
    fn unanswered(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let note = "  no result: it may have run";
            let note = Line::raw(Style::Accent, note.into());
            let line = self.call(&call, Some(note), "$ ");
            self.call_row(&call, line, None, true);
        }
    }

    /// The status line in `width` columns. Parts in display order, each with
    /// a rank: when the line is too wide, the highest rank goes first. The
    /// message and HTTP need attention.
    pub fn status(&self, width: usize) -> Line {
        let mut parts: Vec<(u8, Style, String)> = Vec::new();
        if !self.message.is_empty() {
            parts.push((1, Style::Accent, self.message.clone()));
        }
        parts.push((4, Style::Secondary, safe(&self.meta.head)));
        let filled = self
            .usage
            .last
            .map(|usage| usage.prompt_tokens + usage.completion_tokens);
        let context = match (filled, self.meta.compact_at) {
            (Some(filled), Some(limit)) => {
                Some(format!("{}/{} ctx", tokens(filled), tokens(limit)))
            }
            (Some(filled), None) => Some(format!("{} ctx", tokens(filled))),
            _ => None,
        };
        parts.extend(context.map(|context| (2, Style::Secondary, context)));
        // No cost before this session or a child reports one, and none at
        // all when the profile gives no rates: zero is noise.
        if self.meta.cost && (filled.is_some() || self.children.priced || self.children.unpriced) {
            let mut total = self.usage.clone();
            total.spent(&self.children);
            parts.extend(total.cost().map(|cost| (3, Style::Secondary, cost)));
        }
        if self.meta.http {
            parts.push((1, Style::Accent, "HTTP allowed".into()));
        }
        if !self.pending.is_empty() && self.prompt.text.trim().is_empty() && self.pick.is_none() {
            parts.push((
                2,
                Style::Secondary,
                "enter interrupts and sends queued".into(),
            ));
        }
        loop {
            let used: usize = parts.iter().map(|(_, _, part)| columns(part) + 3).sum();
            if used - 3 <= width || parts.len() == 1 {
                let parts = parts.into_iter().map(|(_, style, part)| (style, part));
                return Line::parts(parts).clip(width);
            }
            let drop = (0..parts.len()).max_by_key(|&i| parts[i].0).unwrap();
            parts.remove(drop);
        }
    }
    /// A request's observed phase, never a stand-in for a busy turn: a call
    /// the request made names it `tooling`, or `agenting` while one of them
    /// waits on a child, and the top rule carries it.
    fn phase(&self) -> Option<String> {
        // A turn another view started: this view knows it runs, not what its
        // model is doing, and times it from the record's own clock.
        let activity = if self.calls.iter().any(|call| call.tool == "agent") {
            "agenting"
        } else if !self.calls.is_empty() {
            "tooling"
        } else {
            match (self.model_activity, self.following) {
                (Some(ModelActivity::Requested), _) => "requested",
                (Some(ModelActivity::Generating), _) => "generating",
                (None, true) => self.working(),
                (None, false) => return None,
            }
        };
        let elapsed = self.since.map(|since| self.clock.since(since));
        let spinner = self.spinner()?;
        Some(match elapsed {
            Some(elapsed) => format!("{spinner} {activity} {}", duration(elapsed, false)),
            None => format!("{spinner} {activity}"),
        })
    }
    /// The spinner and the clock, without the word: what the top rule shows
    /// when the row is too narrow for the word.
    fn timed(&self) -> Option<String> {
        let elapsed = self.since.map(|since| self.clock.since(since))?;
        Some(format!("{} {}", self.spinner()?, duration(elapsed, false)))
    }
    /// The spinner alone: what the top rule keeps of the phase when the row
    /// is too narrow for its word and its clock.
    fn spinner(&self) -> Option<String> {
        if !self.asking.is_empty() {
            return None;
        }
        let elapsed = self.since.map(|since| self.clock.since(since));
        Some(elapsed.map_or(FRAMES[0], frame).to_string())
    }
    /// Local cancellation must hide the request before its final events arrive.
    pub fn model_stopped(&mut self) {
        self.model_activity = None;
    }
    /// What the redraw loop watches of a running turn: its whole seconds and
    /// the spinner's step. The screen is redrawn when either changes.
    pub fn tick(&self) -> Option<(u64, u128)> {
        let elapsed = self.clock.since(self.since?);
        Some((elapsed.as_secs(), elapsed.as_millis() / SPIN.as_millis()))
    }
    /// Switching views drops local presentation only; the authority keeps
    /// accepted and queued input, including its recovery disposition.
    pub fn select(&mut self) {
        self.scroll = 0;
        self.pending.clear();
        self.agents.clear();
        self.selection = None;
        self.update(Event::Reset);
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
        // What the old session showed here: its compaction, its error, its
        // list and its question. The draft stays, as it was typed.
        self.compacting = false;
        self.group = None;
        self.retract = 0;
        self.opened.clear();
        self.folds.clear();
        self.message.clear();
        self.pick = None;
        self.confirm = None;
        self.prompt.forget();
    }
    /// The transcript's unfinished rows, after the log: the reply still
    /// streaming, the calls still running, and the turn's activity. They take
    /// the place the finished rows will, so nothing moves when one lands.
    pub fn tail(&self) -> Vec<Line> {
        let width = self.limit();
        let mut rows = Vec::new();
        // The last row the parser read stays pending only until the next row
        // says whether it was a heading's, so it is drawn as the live row it
        // is, in the place it will keep.
        if let Some(line) = self.blocks.pending() {
            rows.extend(line.wrap(width));
        }
        if !self.stream.is_empty() {
            // The blank line the text's own rows will carry once printed.
            if self.blank {
                rows.push(Line(Vec::new()));
            }
            let (stream, _, _) = layout(&self.stream, "", "", width, 0);
            rows.extend(
                stream
                    .into_iter()
                    .map(|row| Line::raw(self.stream_style, row)),
            );
        }
        let asked = self
            .asking
            .front()
            .map(|ask| ask.question.tool_call_id.as_str());
        let calls: Vec<Line> = (self.calls.iter())
            .filter(|call| Some(call.id.as_str()) != asked)
            .flat_map(|call| {
                let elapsed = self.clock.since(call.since);
                let note = Line::raw(Style::Secondary, format!("  {}", duration(elapsed, false)));
                // The spinner stands where the `$` of its finished row will.
                let prefix = format!("{} ", frame(elapsed));
                // Live rows still need screen coordinates, without hanging
                // indents. Finished calls bypass this layout entirely.
                let line = self.call(call, Some(note), &prefix);
                layout(&line.text(), "", "", width, 0)
                    .0
                    .into_iter()
                    .map(|text| Line::raw(Style::Secondary, text))
            })
            .collect();
        // Calls take the block after the reply, set apart from the transcript
        // above. The turn's phase shows in the input's top rule, not here.
        if !calls.is_empty() {
            if self.last.is_some_and(|last| last != Row::Call) {
                rows.push(Line(Vec::new()));
            }
            rows.extend(calls);
        }
        // Prompts sent while the turn runs wait at the end of the chat, where
        // the turn will read them: numbered when several wait, so a queue
        // reads as a list, and set apart from the rows above it.
        if !self.pending.is_empty() {
            if !rows.is_empty() || self.last.is_some_and(|last| last != Row::Text) {
                rows.push(Line(Vec::new()));
            }
            let many = self.pending.len() > 1;
            rows.extend((self.pending.iter().enumerate()).map(|(index, text)| {
                let number = many.then(|| format!("{}. ", index + 1));
                self.waiting(number.as_deref(), text)
            }));
        }
        rows
    }
    /// The rows pinned under the transcript, at most `height`, and the
    /// cursor's row and column: the strip, the framed input, the picker, and
    /// the status line as the last row.
    #[cfg(test)]
    pub fn input(&self, height: usize) -> (Vec<Line>, usize, usize) {
        let pinned = self.pinned(height);
        (pinned.rows, pinned.row, pinned.column)
    }
    /// The file `text`, a row of the transcript, names: the output of the
    /// call that row shows, when it is one.
    pub fn call_output(&self, text: &str) -> Option<&str> {
        self.outputs.get(text).map(String::as_str)
    }
    /// A click on a row of the transcript: the file a finished call wrote, or
    /// a block of calls the row folds or opens. `Relay` reads the transcript
    /// again, which is how a folded block comes back and an open one folds.
    pub fn row_click(&mut self, text: &str) -> Action {
        if let Some(output) = self.call_output(text) {
            return Action::View(output.to_owned());
        }
        let Some(key) = self.folds.get(text).cloned() else {
            return Action::None;
        };
        if !self.opened.remove(&key) {
            if self.opened.len() >= OUTPUTS {
                self.opened.clear();
            }
            self.opened.insert(key);
        }
        Action::Relay
    }
    /// What a click at `column` of `row`, counted from the screen's top,
    /// does: `None` over a row that asks for nothing, or a row of the
    /// transcript, which the view resolves itself.
    pub fn hit(&self, column: usize, row: usize, height: usize) -> Option<Click> {
        let pinned = self.pinned(height);
        let top = height.saturating_sub(pinned.rows.len());
        let spans = pinned.hits.get(row.checked_sub(top)?)?;
        (spans.iter())
            .find(|hit| hit.start <= column && column < hit.end)
            .map(|hit| hit.click)
    }
    /// A mouse event: the wheel scrolls the transcript, and the primary
    /// button acts on what the row it pressed says a click does. `None` when
    /// the event asked for nothing.
    pub fn mouse(&mut self, mouse: &Mouse, now: Instant) -> Option<Action> {
        // A drag and a release act on no row: they are the selection's, not a
        // press's, and they leave the status line's message alone.
        match mouse.code {
            Code::WheelUp | Code::WheelDown | Code::Click => self.message.clear(),
            _ => return None,
        }
        match mouse.code {
            Code::WheelUp => {
                self.scroll = self.scroll.saturating_add(WHEEL).min(self.scroll_max);
                return None;
            }
            Code::WheelDown => {
                self.scroll = self.scroll.saturating_sub(WHEEL);
                return None;
            }
            _ => {}
        }
        // A second press on the same cell, soon after the first, takes the
        // list's choice rather than only marking it.
        let twice = self.clicked.take().is_some_and(|(at, column, row)| {
            (column, row) == (mouse.column, mouse.row) && now.duration_since(at) <= TWICE
        });
        self.clicked = Some((now, mouse.column, mouse.row));
        match self.hit(mouse.column, mouse.row, self.height)? {
            Click::Latest => {
                self.scroll = 0;
                None
            }
            Click::Session => Some(Action::Run(Command {
                name: "session",
                arg: None,
            })),
            Click::Answer(yes) => {
                let key = Key::new(Code::Char(match yes {
                    true => 'y',
                    false => 'n',
                }));
                Some(self.answer(&Input::Key(key), now))
            }
            Click::Jump(start) => {
                self.prompt.leap(start);
                None
            }
            Click::Cancel => (self.activity.is_some()).then_some(Action::Cancel),
            Click::Pick(index) => {
                self.pick.as_mut()?.choose(index);
                twice.then(|| self.take_pick(true))
            }
        }
    }
    /// A press on a cell no click acts on holds it: the start of a
    /// selection.
    pub fn hold(&mut self, mouse: &Mouse) {
        let cell = (mouse.row, mouse.column);
        self.selection = Some(Selection {
            start: cell,
            end: cell,
        });
    }
    /// The cell the pointer is over now: the selection grows to it.
    pub fn drag(&mut self, mouse: &Mouse) {
        if let Some(selection) = &mut self.selection {
            selection.end = (mouse.row, mouse.column);
        }
    }
    /// The selection a release ends, taken so the next frame draws none of
    /// it. `None` when the press that began it was a click.
    pub fn released(&mut self) -> Option<Selection> {
        self.selection.take()
    }
    /// The rows pinned under the transcript, what a click on each does, and
    /// the cursor's place among them.
    pub fn pinned(&self, height: usize) -> Pinned {
        let width = self.limit();
        // The status line is the last row, and a question that waits for an
        // answer is never dropped.
        let status = usize::from(height > 1);
        // The rules, one prompt row, and the status line have rows of their
        // own; the question takes what is left of a short screen.
        let approval = self.approval(width, height.saturating_sub(4));
        let mut picker = match &self.pick {
            Some(pick) => pick.rows(width, (height / 2).max(2)),
            None => Vec::new(),
        };
        // The prompt takes at most half the screen, and what the rest leaves.
        // A blank row sets the whole block, rules and all, off from the
        // transcript above it.
        let fixed = status + approval.len() + 3 + picker.len();
        let room = height.saturating_sub(fixed);
        let (mut prompt, mut row, column, mut above, total) =
            self.prompt_rows((height / 2).max(3).min(room.max(1)));
        // Too tall for the screen: the picker gives way, then the prompt's
        // rows before the cursor, then those after it. The rules and the
        // status line stay.
        let mut over = (fixed + prompt.len()).saturating_sub(height);
        if over > 0 {
            // The count is the picker's last row and stays: the item rows
            // above it give way first, so a short screen still says how many
            // items the word leaves.
            let items = picker.len().saturating_sub(1);
            let drop = over.min(items);
            if drop > 0 {
                let count = picker.pop().unwrap();
                picker.truncate(picker.len() - drop);
                picker.push(count);
            }
            over -= drop;
        }
        if over > 0 {
            let drop = over.min(row);
            prompt.drain(..drop);
            row -= drop;
            above += drop;
            over -= drop;
        }
        if over > 0 {
            prompt.truncate(prompt.len().saturating_sub(over).max(1));
        }
        let fixed = status + approval.len() + 3 + prompt.len() + picker.len();
        // The strip: the question, the working children, then the way back
        // from a scroll. Nothing else sits above the top rule.
        let mut strip = approval;
        let room = height.saturating_sub(fixed + usize::from(self.scroll > 0));
        let children = self.children(width, room.min(4));
        strip.extend(children);
        let back = (self.scroll > 0 && strip.len() + fixed < height).then(|| {
            strip.push(self.scrolled(width));
            strip.len() - 1
        });
        let below = total.saturating_sub(above + prompt.len());
        // A strip row of its own already sets the block off: the way back
        // from a scroll is mostly blank, so a blank above it reads as two.
        let gap = usize::from(strip.is_empty());
        let mut row = gap + strip.len() + 1 + row;
        // What a click on each row does, in the order the rows are added: the
        // question's keys, and then the row that says a scroll is in effect.
        let mut strip_hits: Vec<Vec<Hit>> = strip.iter().map(answers).collect();
        if let Some(index) = back {
            strip_hits[index] = vec![Hit {
                start: 0,
                end: width,
                click: Click::Latest,
            }];
        }
        // The picker's last row is its count, which a click does not act on.
        let items = picker.len().saturating_sub(1);
        let pick = self.pick.as_ref().map(|pick| (pick, (height / 2).max(2)));
        let mut rows = Vec::new();
        let mut hits: Vec<Vec<Hit>> = Vec::new();
        let mut add = |line: Line, line_hits: Vec<Hit>| {
            rows.push(line);
            hits.push(line_hits);
        };
        for _ in 0..gap {
            add(Line(Vec::new()), Vec::new());
        }
        for (line, line_hits) in strip.into_iter().zip(strip_hits) {
            add(line, line_hits);
        }
        // One row's tightness is the other's: both counts say `more` or
        // neither does, and the two stay in one column.
        let more = self.fits_more(above, below);
        let top = self.top_rule_counted(above, more);
        let top_hits = self.rule_hits(&top, above, false);
        add(top, top_hits);
        for line in prompt {
            add(line, Vec::new());
        }
        let bottom = self.bottom_rule_counted(below, more);
        let mut bottom_hits = self.rule_hits(&bottom, below, true);
        bottom_hits.extend(self.badge_hit(&bottom));
        add(bottom, bottom_hits);
        let mut picker = picker.into_iter();
        for index in 0..items {
            let line = picker.next().unwrap_or_else(|| Line(Vec::new()));
            let hit = pick.and_then(|(pick, cap)| pick.at(index, cap));
            let line_hits = hit.map(|index| {
                vec![Hit {
                    start: 0,
                    end: width,
                    click: Click::Pick(index),
                }]
            });
            add(line, line_hits.unwrap_or_default());
        }
        // The count row that closes the list: a click on it asks for nothing.
        for line in picker {
            add(line, Vec::new());
        }
        if status == 1 {
            add(self.status(width), Vec::new());
        }
        // A screen shorter than the frame keeps the prompt's row and gives up
        // the rows above it, then the ones under it.
        if rows.len() > height {
            let drop = (rows.len() - height).min(row);
            rows.drain(..drop);
            hits.drain(..drop);
            row -= drop;
            rows.truncate(height);
            hits.truncate(height);
        }
        Pinned {
            rows,
            row,
            column,
            hits,
        }
    }
    /// What the rules say a click does: the turn's phase cancels it, and a
    /// count of the prompt's hidden rows moves the cursor to that end.
    fn rule_hits(&self, line: &Line, count: usize, bottom: bool) -> Vec<Hit> {
        let mut hits = Vec::new();
        let phase = [self.phase(), self.timed(), self.spinner()]
            .into_iter()
            .flatten()
            .find_map(|phase| span(line, phase.trim()));
        if let Some((start, end)) = phase {
            hits.push(Hit {
                start,
                end,
                click: Click::Cancel,
            });
        }
        if count > 0 {
            // The word is there only when the row could hold it: the count
            // itself is what a click lands on either way.
            let glyph = match bottom {
                true => '\u{2193}',
                false => '\u{2191}',
            };
            let label = format!("{glyph} {count}");
            if let Some((start, end)) = span(line, &label) {
                hits.push(Hit {
                    start,
                    end,
                    click: Click::Jump(!bottom),
                });
            }
        }
        hits
    }
    /// The session's name in the bottom rule opens the list of sessions. It
    /// is clicked where it is drawn: the row closes with three rule cells,
    /// and the run of cells before them is the name, however much of it a
    /// count left.
    fn badge_hit(&self, line: &Line) -> Vec<Hit> {
        let cells: Vec<char> = line.text().chars().collect();
        let end = cells.len().saturating_sub(3);
        let start = (0..end)
            .rev()
            .take_while(|index| cells[*index] != '\u{2500}')
            .last()
            .unwrap_or(end);
        match start < end {
            true => vec![Hit {
                start,
                end,
                click: Click::Session,
            }],
            false => Vec::new(),
        }
    }
    /// The question a call waits on, and the keys that answer it: a costly
    /// command's, or a call's own. A short screen keeps its first row and the
    /// keys, and gives up the detail between them.
    fn approval(&self, width: usize, room: usize) -> Vec<Line> {
        let mut rows = self.question_rows(width);
        if rows.len() > room.max(1) {
            let keys = rows.pop().unwrap();
            rows.truncate(room.saturating_sub(1).max(1));
            rows.push(keys);
        }
        rows
    }
    /// Every row of the question, before the screen's height is known.
    fn question_rows(&self, width: usize) -> Vec<Line> {
        if let Some(confirm) = &self.confirm {
            let question = Line::raw(Style::Accent, "? ".into())
                .and(Style::Plain, safe(&confirm.question))
                .clip(width);
            let keys = ["y goes ahead", "n or esc keeps things as they are"];
            return vec![
                question,
                Line::parts(keys.map(|key| (Style::Accent, key.into()))).clip(width),
            ];
        }
        let Some(ask) = self.asking.front() else {
            return Vec::new();
        };
        let mut rows = self.request(ask);
        let keys = ["y runs it once", "n declines", "esc cancels the turn"];
        rows.push(Line::parts(keys.map(|key| (Style::Accent, key.into()))).clip(width));
        rows
    }
    /// The session's working children, one row each, the spinner standing
    /// where a task's `$` does; and how many are out of sight, count first.
    fn children(&self, width: usize, room: usize) -> Vec<Line> {
        let working: Vec<&String> = (self.agents.iter())
            .filter(|(_, busy)| *busy)
            .map(|(name, _)| name)
            .collect();
        let count = working.len();
        let room = room.min(4);
        if room == 0 || count == 0 {
            return Vec::new();
        }
        let show = room.saturating_sub(usize::from(count > room));
        let frame = self
            .since
            .map_or(FRAMES[0], |since| frame(self.clock.since(since)));
        let mut rows: Vec<Line> = (working.iter().take(show))
            .map(|name| {
                Line::raw(Style::Accent, format!("{frame} "))
                    .and(
                        Style::Secondary,
                        format!("working \u{b7} /session {}", safe(name)),
                    )
                    .clip(width)
            })
            .collect();
        if show < count {
            let more = format!("{} more agents \u{b7} /session", count - show);
            rows.push(Line::raw(Style::Secondary, more).clip(width));
        }
        rows
    }
    /// The way back to the newest row, right-aligned, while scrolled back.
    fn scrolled(&self, width: usize) -> Line {
        let key = self
            .keys
            .first(Bound::ScrollLatest)
            .map_or_else(|| "esc".to_owned(), |key| key.name());
        let text = format!("\u{2193} latest message \u{b7} {key}");
        let pad = width.saturating_sub(columns(&text));
        Line::raw(Style::Accent, format!("{}{text}", " ".repeat(pad)))
    }
    /// The prompt's rows, at most `cap`: the window holds real rows only, the
    /// cursor's row among them, and the first row it shows. The rows it hides
    /// are the top rule's to count.
    fn prompt_rows(&self, cap: usize) -> (Vec<Line>, usize, usize, usize, usize) {
        let width = self.limit();
        let prompt = &self.prompt;
        let (rows, row, column) = layout(&prompt.text, "", "", width, prompt.cursor);
        let total = rows.len();
        let cap = cap.max(1);
        if total <= cap {
            let rows = (rows.into_iter())
                .map(|text| Line::raw(Style::Plain, text))
                .collect();
            return (rows, row, column, 0, total);
        }
        // As many rows above the cursor as fit, never past the first or last.
        let start = (row + 1).saturating_sub(cap).min(total - cap);
        let shown: Vec<Line> = (rows[start..start + cap].iter())
            .map(|text| Line::raw(Style::Plain, text.clone()))
            .collect();
        (shown, row - start, column, start, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Call as ToolCall, Function, ToolResult},
        executor::ShellCall,
        session::Attempt,
        ui::prompt::INPUT_LIMIT,
        usage::{Speed, Usage},
    };
    /// The rule an approval in these tests names.
    const WHY: &str = "no shell rule matches: ask";

    fn state() -> State {
        State::new(
            Meta {
                head: "fast".into(),
                environment: "bash -c".into(),
                described: true,
                cost: true,
                ..Meta::default()
            },
            Clock::test(None),
        )
    }
    fn press(state: &mut State, keys: &str) -> Action {
        let mut last = Action::None;
        for ch in keys.chars() {
            let code = match ch {
                '\r' => Code::Enter,
                '\x1b' => Code::Esc,
                '\t' => Code::Tab,
                '\x08' => Code::Backspace,
                ch => Code::Char(ch),
            };
            last = state.key(Key::new(code));
        }
        last
    }
    fn control(state: &mut State, ch: char) -> Action {
        state.key(Key {
            control: true,
            ..Key::new(Code::Char(ch))
        })
    }
    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }
    fn environment(argv: &[&str]) -> crate::executor::Argv {
        let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
        argv.try_into().unwrap()
    }
    fn say(ui: &mut State, message: Message) {
        ui.update(Event::Record(Record::Message { message }));
    }
    fn begin(ui: &mut State) {
        ui.update(Event::Record(Record::Started { at_ms: 0 }));
    }
    fn attempt(ui: &mut State, attempt: Attempt) {
        let body_sha256 = "0123456789abcdef".into();
        ui.update(Event::Record(Record::Attempt(Attempt {
            attempt: 1,
            http_status: 200,
            body_sha256,
            ..attempt
        })));
    }
    /// A turn's end, `ms` after it began, as the turn draws it.
    fn finish(ui: &mut State, result: Result<Outcome>, ms: u64) {
        ui.update(Event::Record(Record::done(&result, ms)));
        ui.finished(&result);
    }
    /// A session's messages shown as the terminal opens it: every record,
    /// not a web replay's bounded tail.
    fn replay(ui: &mut State, messages: &[Message]) {
        let mut history = History::default();
        history.messages = messages.to_vec();
        history.tail = messages
            .iter()
            .filter(|m| m.role != Role::System)
            .cloned()
            .map(|message| Record::Message { message })
            .collect();
        ui.replay(&history);
    }

    #[test]
    fn a_followed_turn_names_the_process_that_can_stop_it() {
        let mut ui = state();
        ui.following = true;
        ui.cancel_refused();
        let rows = texts(&ui.take());
        assert!(
            rows.iter()
                .any(|row| row == "another lh process runs this turn; this view cannot stop it"),
            "{rows:?}"
        );
        // A view that shows no other process's turn says nothing at all.
        let mut ui = state();
        ui.cancel_refused();
        assert!(ui.take().is_empty());
    }

    #[test]
    fn esc_twice_cancels_a_turn_then_twice_clears_the_prompt() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.activity = Some("working");
        // One press does nothing; the second, soon after, cancels the turn.
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(press(&mut ui, "\x1b"), Action::Cancel);
        assert_eq!(ui.prompt.text, "draft", "the text stays with the turn");
        ui.activity = None;
        // A press that acted leaves nothing armed: the next pair starts over.
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn esc_twice_on_an_idle_prompt_clears_it_and_a_single_press_keeps_it() {
        let mut ui = state();
        press(&mut ui, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "draft");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn no_op_esc_after_closing_commands_keeps_the_list_closed() {
        for busy in [false, true] {
            let mut ui = state();
            press(&mut ui, "/r");
            assert!(!listed_closed(&ui));
            ui.activity = busy.then_some("working");
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert!(listed_closed(&ui));
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert!(listed_closed(&ui), "a no-op must not reopen commands");
            assert_eq!(ui.prompt.text, "/r");
            assert_eq!(
                press(&mut ui, "\x1b"),
                if busy { Action::Cancel } else { Action::None }
            );
            assert_eq!(ui.prompt.text, if busy { "/r" } else { "" });
        }
    }

    #[test]
    fn twice_bindings_do_not_arm_when_fallback_edits_or_moves() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([
            ("right".to_owned(), vec!["twice:editor.open".to_owned()]),
            ("backspace".to_owned(), vec!["twice:editor.open".to_owned()]),
        ]))
        .unwrap();
        ui.prompt.set("ab".into());
        ui.prompt.cursor = 0;
        assert_eq!(ui.key(Key::new(Code::Right)), Action::None);
        assert_eq!(ui.key(Key::new(Code::Right)), Action::None);
        assert_eq!(ui.prompt.cursor, 2);
        assert_eq!(
            ui.key(Key::new(Code::Right)),
            Action::None,
            "first no-op arms"
        );
        assert_eq!(ui.key(Key::new(Code::Right)), Action::Edit);
        assert_eq!(ui.key(Key::new(Code::Backspace)), Action::None);
        assert_eq!(ui.key(Key::new(Code::Backspace)), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn recalling_same_length_prompts_does_not_arm_a_twice_binding() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "up".to_owned(),
            vec!["twice:editor.open".to_owned()],
        )]))
        .unwrap();
        ui.prompt.remember("a");
        ui.prompt.remember("b");
        ui.prompt.set("c".into());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "b");
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "a");
    }

    #[test]
    fn editing_keys_can_be_rebound_without_changing_unbound_editing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "shift+enter".to_owned(),
            vec!["editor.open".to_owned()],
        )]))
        .unwrap();
        assert_eq!(ui.key(Key::parse("shift+enter").unwrap()), Action::Edit);
        assert_eq!(ui.key(Key::parse("alt+enter").unwrap()), Action::None);
        assert_eq!(ui.prompt.text, "\n");
    }

    #[test]
    fn a_paste_between_esc_presses_disarms_cancel_and_clear() {
        for busy in [false, true] {
            let mut ui = state();
            press(&mut ui, "draft");
            ui.activity = busy.then_some("working");
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            ui.paste(Some(" pasted\nsecond line"));
            assert_eq!(press(&mut ui, "\x1b"), Action::None);
            assert_eq!(ui.prompt.text, "draft pasted\nsecond line");
            assert_eq!(
                press(&mut ui, "\x1b"),
                if busy { Action::Cancel } else { Action::None }
            );
            assert_eq!(
                ui.prompt.text,
                if busy {
                    "draft pasted\nsecond line"
                } else {
                    ""
                }
            );
        }
    }

    #[test]
    fn a_second_esc_too_late_or_after_another_key_does_not_act() {
        let mut ui = state();
        press(&mut ui, "draft");
        press(&mut ui, "\x1b");
        ui.clock.advance(std::time::Duration::from_secs(2));
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "draft", "too late to count as twice");
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "");
        press(&mut ui, "x");
        press(&mut ui, "\x1b");
        assert_eq!(ui.prompt.text, "x", "typing in between disarms it");
    }

    #[test]
    fn ctrl_c_clears_then_quits_and_a_turn_comes_first() {
        let mut ui = state();
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.prompt.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        ui.activity = Some("working");
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
    }

    #[test]
    fn a_configured_key_runs_its_actions_and_an_unbound_one_types_nothing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([
            ("ctrl+e".to_owned(), vec!["editor.open".to_owned()]),
            ("ctrl+g".to_owned(), Vec::new()),
        ]))
        .unwrap();
        assert_eq!(control(&mut ui, 'e'), Action::Edit);
        assert_eq!(control(&mut ui, 'g'), Action::None);
        assert_eq!(ui.prompt.text, "");
    }

    #[test]
    fn an_action_whose_condition_fails_falls_through_to_editing() {
        let mut ui = state();
        ui.keys = Bindings::parse(&std::collections::BTreeMap::from([(
            "up".to_owned(),
            vec!["app.quit".to_owned()],
        )]))
        .unwrap();
        // Quit needs an empty prompt; with text, Up is the prompt's own key.
        ui.prompt.set("a\nb".into());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::None);
        assert_eq!(ui.prompt.text, "a\nb");
        ui.prompt.set(String::new());
        assert_eq!(ui.key(Key::new(Code::Up)), Action::Quit);
    }

    #[test]
    fn keys_edit_send_and_recall() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "hello\r"), Action::Send("hello".into()));
        assert_eq!(ui.prompt.text, "");
        assert_eq!(press(&mut ui, "   \r"), Action::None);
        ui.prompt.set(String::new());
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "hello");
        ui.key(Key::new(Code::Down));
        assert_eq!(ui.prompt.text, "");
        // A newline, then Up moves within the prompt before reaching history.
        press(&mut ui, "ab");
        ui.key(Key {
            shift: true,
            ..Key::new(Code::Enter)
        });
        press(&mut ui, "c");
        // Outside the kitty protocol, Alt-Enter and Ctrl-J are the newline.
        ui.key(Key {
            alt: true,
            ..Key::new(Code::Enter)
        });
        ui.key(Key {
            control: true,
            ..Key::new(Code::Char('j'))
        });
        assert_eq!(ui.prompt.text, "ab\nc\n\n");
        press(&mut ui, "\x08\x08");
        ui.key(Key::new(Code::Up));
        assert_eq!((ui.prompt.text.as_str(), ui.prompt.cursor), ("ab\nc", 1));
        ui.key(Key {
            alt: true,
            ..Key::new(Code::Char('x'))
        });
        press(&mut ui, "\x08\x08");
        assert_eq!(ui.prompt.text, "b\nc", "alt keys type nothing");
        ui.prompt.set("one two.three  ".into());
        control(&mut ui, 'w');
        assert_eq!(ui.prompt.text, "one ");
        control(&mut ui, 'u');
        assert_eq!(ui.prompt.text, "");
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'g'), Action::Edit);
        ui.edited("from editor\n".into());
        assert_eq!(ui.prompt.text, "from editor");
        ui.activity = Some("working");
        // A prompt sent now is queued by the UI, not refused.
        assert_eq!(press(&mut ui, "\r"), Action::Send("from editor".into()));
        assert_eq!(control(&mut ui, 'c'), Action::Cancel);
        ui.activity = None;
        press(&mut ui, "draft");
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert_eq!(ui.prompt.text, "");
        assert_eq!(control(&mut ui, 'c'), Action::Quit);
        assert_eq!(control(&mut ui, 'd'), Action::Quit);
    }

    #[test]
    fn empty_send_interrupts_only_when_input_is_queued() {
        let mut ui = state();
        assert_eq!(press(&mut ui, "\r"), Action::None);
        ui.queued("one");
        ui.queued("two");
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.pending, ["one", "two"], "the authority owns delivery");
        ui.prompt.set(" \t".into());
        assert_eq!(press(&mut ui, "\r"), Action::SendNow);
        assert_eq!(ui.prompt.text, " \t", "keep an unsent whitespace draft");
        ui.prompt.set("another".into());
        assert_eq!(press(&mut ui, "\r"), Action::Send("another".into()));
        ui.pending(Vec::new());
        assert_eq!(press(&mut ui, "\r"), Action::None);
    }

    #[test]
    fn empty_send_interrupts_an_approval_without_answering_it() {
        let mut ui = state();
        let now = Instant::now();
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: "true".into(),
                description: String::new(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            now,
        );
        ui.queued("follow-up");
        assert_eq!(
            ui.answer(&Input::Key(Key::new(Code::Enter)), now),
            Action::SendNow
        );
        assert!(
            ui.asking(),
            "only the authority closes the unanswered approval"
        );
        assert_eq!(ui.pending, ["follow-up"]);
        ui.pending(Vec::new());
        assert_eq!(
            ui.answer(&Input::Key(Key::new(Code::Enter)), now),
            Action::None
        );
    }

    /// Where a click with this effect lands, for the tests that press it.
    fn at(ui: &State, click: Click) -> (usize, usize) {
        let pinned = ui.pinned(ui.height);
        let top = ui.height - pinned.rows.len();
        for (row, hits) in pinned.hits.iter().enumerate() {
            for hit in hits {
                if hit.click == click {
                    return (top + row, hit.start);
                }
            }
        }
        panic!("no {click:?} on the frame");
    }
    fn click(ui: &mut State, at: (usize, usize)) -> Option<Action> {
        let (row, column) = at;
        let now = ui.clock.now();
        ui.mouse(
            &Mouse {
                code: Code::Click,
                column,
                row,
            },
            now,
        )
    }

    #[test]
    fn a_click_does_what_the_row_it_lands_on_says() {
        let mut ui = state();
        // The way back from a scroll: the newest row.
        ui.update(Event::Text {
            content: (0..400).map(|n| format!("row {n}\n")).collect(),
        });
        ui.take();
        ui.scroll = 3;
        ui.scroll_max = 3;
        let back = at(&ui, Click::Latest);
        assert_eq!(click(&mut ui, back), None);
        assert_eq!(ui.scroll, 0, "the way back returns to the newest row");
        // The session's name opens the list of sessions.
        let badge = at(&ui, Click::Session);
        assert_eq!(
            click(&mut ui, badge),
            Some(Action::Run(Command {
                name: "session",
                arg: None
            }))
        );
        // A list's row: one click chooses it, a second takes it.
        ui.offer("profile", "", items(&["one", "two"], "one"));
        let row = at(&ui, Click::Pick(1));
        assert_eq!(click(&mut ui, row), None);
        assert_eq!(ui.pick.as_ref().unwrap().chosen().unwrap().label, "two");
        assert!(matches!(click(&mut ui, row), Some(Action::Run(_))));
        assert!(ui.pick.is_none(), "taken, so closed");
        // A question's hints answer it, each with its own key.
        // Asked before the guard began, so the first click answers it.
        let asked = ui.clock.now() - GUARD;
        ui.ask_display(
            crate::runtime::Question {
                id: 1,
                run: 2,
                tool_call_id: "call".into(),
                call: "true".into(),
                description: String::new(),
                details: "details".into(),
                child: None,
                why: "ask".into(),
            },
            asked,
        );
        let no = at(&ui, Click::Answer(false));
        assert_eq!(
            click(&mut ui, no),
            Some(Action::Answer {
                run: 2,
                id: 1,
                choice: Approval::Deny,
            })
        );
        ui.ask_display(
            crate::runtime::Question {
                id: 2,
                run: 3,
                tool_call_id: "call".into(),
                call: "true".into(),
                description: String::new(),
                details: "details".into(),
                child: None,
                why: "ask".into(),
            },
            asked,
        );
        let yes = at(&ui, Click::Answer(true));
        assert_eq!(
            click(&mut ui, yes),
            Some(Action::Answer {
                run: 3,
                id: 2,
                choice: Approval::AllowOnce,
            })
        );
    }

    #[test]
    fn a_finished_calls_row_names_the_file_its_output_went_to() {
        let mut ui = state();
        let call = Call {
            id: "c1".into(),
            description: String::new(),
            command: "pwd".into(),
            input: None,
            output: Some("c1.out".into()),
            view: false,
            tool: "shell",
            since: ui.clock.now(),
        };
        let message = Message {
            tool_call_id: Some("c1".into()),
            result: Some(ToolResult {
                elapsed_ms: Some(1_200),
                ..ToolResult::new(crate::conversation::Status::Exited)
            }),
            ..Message::text(Role::Tool, "output".into())
        };
        ui.result(&call, &message);
        let row = texts(&ui.take()).remove(0);
        assert!(row.starts_with("$ pwd"), "{row:?}");
        // The row a click lands on opens the file, never the output's text.
        assert_eq!(ui.call_output(&row), Some("c1.out"));
        assert_eq!(ui.call_output("$ pwd"), None, "the note is part of the row");
    }

    #[test]
    fn the_turns_phase_cancels_it() {
        let mut ui = state();
        ui.activity = Some("working");
        ui.model_activity = Some(ModelActivity::Generating);
        ui.since = Some(ui.clock.now());
        let phase = at(&ui, Click::Cancel);
        assert_eq!(click(&mut ui, phase), Some(Action::Cancel));
        // Nothing runs, so the phase is gone and the row cannot be clicked.
        ui.activity = None;
        ui.model_activity = None;
        ui.since = None;
        assert!(ui.phase().is_none());
    }

    #[test]
    fn a_prompt_sent_during_a_turn_waits_in_the_chat_and_enters_where_it_can() {
        let mut ui = state();
        ui.width = 30;
        ui.user("first");
        ui.take();
        // The UI queues it: it waits at the end of the chat, where the turn
        // will read it, with its first line and an ellipsis for the rest.
        assert_eq!(
            press(&mut ui, "second\nline\r"),
            Action::Send("second\nline".into())
        );
        ui.queued("second\nline");
        assert_eq!(texts(&ui.tail()), ["", "» second …"]);
        // The input frame holds the prompt alone: no queued row sits in it.
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        assert_eq!(texts(&live)[..2], ["", rule.as_str()]);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
        // Two wait as a list, each with its place.
        ui.queued("third");
        assert_eq!(
            texts(&ui.tail()),
            ["", "» 1. second …", "» 2. third"],
            "several read as a list"
        );
        ui.entered("second\nline");
        ui.entered("third");
        assert_eq!(
            texts(&ui.take()),
            ["", "second", "line", "", "third"],
            "set apart like a sent prompt"
        );
        assert!(ui.tail().is_empty(), "nothing waits");
    }

    #[test]
    fn authoritative_queue_resync_leaves_the_unsent_draft_alone() {
        let mut ui = state();
        ui.queued("already delivered");
        ui.prompt.set("unsent\nwhole draft".into());
        ui.pending(vec!["still queued\nwhole input".into()]);
        assert_eq!(ui.pending, ["still queued\nwhole input"]);
        assert_eq!(ui.prompt.text, "unsent\nwhole draft");
        ui.pending(Vec::new());
        assert!(ui.pending.is_empty());
        assert_eq!(ui.prompt.text, "unsent\nwhole draft");
    }

    #[test]
    fn prompts_the_turn_never_took_return_to_the_prompt() {
        let mut ui = state();
        ui.queued("one");
        ui.queued("two");
        ui.prompt.set("draft".into());
        ui.returned(vec!["one".into(), "two".into()]);
        assert_eq!(ui.prompt.text, "one\n\ntwo\n\ndraft");
        assert_eq!(texts(&ui.take()), ["returned 2 queued prompts"]);
        // Nothing waits anymore.
        let (live, _, _) = ui.input(10);
        assert!(!texts(&live).iter().any(|line| line.starts_with('»')));
    }

    #[test]
    fn returned_prompts_remain_whole_in_history_when_the_display_is_clipped() {
        let mut ui = state();
        let first = format!("first{}", "x".repeat(INPUT_LIMIT - 5));
        let second = format!("second{}", "y".repeat(INPUT_LIMIT - 6));
        ui.returned(vec![first.clone(), second.clone()]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, second);
        ui.prompt.key(Key::new(Code::Up)).unwrap();
        assert_eq!(ui.prompt.text, first);
    }

    #[test]
    fn only_working_children_are_above_input_without_moving_its_cursor() {
        let mut ui = state();
        ui.meta.id = "parent".into();
        ui.agents = vec![
            ("parent/draft".into(), false),
            ("parent/review".into(), true),
        ];
        let (rows, row, column) = ui.input(8);
        let rule = rule(&ui);
        let rows = texts(&rows);
        assert_eq!(
            rows[..2],
            ["⢄ working · /session parent/review", rule.as_str()]
        );
        assert_eq!(rows[2], "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        for height in 1..8 {
            let (rows, row, _) = ui.input(height);
            assert!(rows.len() <= height);
            assert!(row < rows.len());
        }
        ui.select();
        assert!(ui.agents.is_empty());
    }

    #[test]
    fn idle_children_leave_no_strip_or_overflow() {
        let mut ui = state();
        let (without_agents, _, _) = ui.input(8);
        ui.agents = (0..10).map(|i| (format!("parent/{i}"), false)).collect();
        let (rows, _, _) = ui.input(8);
        assert_eq!(texts(&rows), texts(&without_agents));
    }

    #[test]
    fn agent_strip_overflow_counts_only_working_children() {
        let mut ui = state();
        ui.agents = (0..10)
            .map(|i| (format!("parent/{i}"), i % 2 == 1))
            .collect();
        let (rows, row, column) = ui.input(8);
        let rule = rule(&ui);
        assert_eq!(
            texts(&rows)[..4],
            [
                "⢄ working · /session parent/1",
                "⢄ working · /session parent/3",
                "3 more agents · /session",
                rule.as_str(),
            ]
        );
        assert_eq!((row, column), (4, 0), "the caret is on the prompt");
        for (_, busy) in &mut ui.agents {
            *busy = false;
        }
        let (rows, _, _) = ui.input(8);
        assert!(!texts(&rows).iter().any(|line| line.contains("/session")));
    }

    #[test]
    fn returned_prompts_are_cut_to_the_prompt_limit_keeping_the_draft() {
        let mut ui = state();
        let long = "x".repeat(INPUT_LIMIT);
        ui.queued(&long);
        ui.prompt.set("draft".into());
        ui.returned(vec![long]);
        assert!(ui.prompt.text.len() <= INPUT_LIMIT);
        assert!(ui.prompt.text.ends_with("\n\ndraft"));
        assert_eq!(ui.message, "InputLimit");
    }

    #[test]
    fn ctrl_c_clears_the_prompt_and_up_brings_it_back() {
        let mut ui = state();
        press(&mut ui, "one two");
        control(&mut ui, 'c');
        assert_eq!(ui.prompt.text, "");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "one two");
        // Ctrl-Z is no key of the prompt's.
        control(&mut ui, 'z');
        assert_eq!(ui.prompt.text, "one two");
    }

    #[test]
    fn paste_is_bounded() {
        let mut ui = state();
        let long = "z".repeat(INPUT_LIMIT);
        ui.paste(Some(&long));
        ui.paste(Some("more"));
        assert_eq!(ui.message, "InputLimit");
        assert_eq!(ui.prompt.text.len(), INPUT_LIMIT);
        let mut ui = state();
        ui.paste(None);
        assert_eq!(
            (ui.message.as_str(), ui.prompt.text.as_str()),
            ("InputLimit", "")
        );
    }

    fn tab(state: &mut State) -> Action {
        state.key(Key::new(Code::Tab))
    }
    fn arrow(state: &mut State, code: Code) {
        state.key(Key::new(code));
    }
    /// The open list's rows under the prompt, the count last.
    fn listed(state: &State) -> Vec<String> {
        state.listed().unwrap()
    }
    fn rule(state: &State) -> String {
        state.top_rule().text()
    }
    fn items(names: &[&str], current: &str) -> Vec<Item> {
        (names.iter())
            .map(|name| Item {
                value: name.to_string(),
                label: name.to_string(),
                detail: String::new(),
                current: *name == current,
                ..Item::default()
            })
            .collect()
    }

    #[test]
    fn typing_slash_opens_the_commands_and_each_letter_filters_them() {
        let mut ui = state();
        press(&mut ui, "/");
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", usages().count()));
        press(&mut ui, "r");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   rewind"), "{rows:?}");
        press(&mut ui, "x");
        assert!(listed_closed(&ui), "no match closes the list");
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/r");
        assert!(!listed_closed(&ui), "a backspace that matches reopens it");
        press(&mut ui, " ");
        assert!(listed_closed(&ui), "a space ends the name");
        // Text set without typing does not open the list; the next key does.
        ui.prompt.set("/r".into());
        assert!(listed_closed(&ui));
        press(&mut ui, "\x08");
        assert_eq!(ui.prompt.text, "/");
        assert!(!listed_closed(&ui));
    }

    #[test]
    fn tab_completes_one_command_and_lists_several() {
        let mut ui = state();
        press(&mut ui, "/pr");
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/profile ");
        ui.prompt.set("/he".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/help", "a bare command takes no space");
        // A bare `/` lists every command; typing filters, prefixes first.
        ui.prompt.set("/".into());
        tab(&mut ui);
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), &format!("{0}/{0}", usages().count()));
        assert!(rows[0].starts_with("›   new [TEXT]      start a new session"));
        press(&mut ui, "n");
        let rows = listed(&ui);
        assert!(rows[0].starts_with("›   new [TEXT]"), "{rows:?}");
        assert!(rows[1].starts_with("    name [TEXT]"), "{rows:?}");
        arrow(&mut ui, Code::Down);
        // Tab fills in the choice and its space, without running it.
        assert_eq!(tab(&mut ui), Action::None);
        assert_eq!(ui.prompt.text, "/name ");
        assert!(listed_closed(&ui));
        // Enter runs the choice.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "hel");
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command {
                name: "help",
                arg: None
            })
        );
        // Esc closes the list and keeps the text; it does not open the editor.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "re");
        assert_eq!(press(&mut ui, "\x1b"), Action::None);
        assert_eq!(ui.prompt.text, "/re");
        assert!(listed_closed(&ui));
        // A space ends the command name, and the list.
        ui.prompt.set("/".into());
        tab(&mut ui);
        press(&mut ui, "new ");
        assert!(listed_closed(&ui));
        // An argument with choices asks the UI for them.
        ui.prompt.set("/profile fa".into());
        assert_eq!(tab(&mut ui), Action::Pick("profile", "fa".into()));
        ui.prompt.set("/rewind ".into());
        assert_eq!(tab(&mut ui), Action::Pick("rewind", String::new()));
        ui.prompt.set("/new plan".into());
        assert_eq!(tab(&mut ui), Action::None);
        ui.prompt.set("/bogus".into());
        tab(&mut ui);
        assert_eq!(ui.prompt.text, "/bogus", "no match leaves the word");
        press(&mut ui, "\r");
        assert_eq!(ui.message, "UnknownCommand");
        assert_eq!(ui.prompt.text, "/bogus", "a failed command stays to fix");
        ui.prompt.set(String::new());
        assert_eq!(
            press(&mut ui, " :not a command\r"),
            Action::Send(" :not a command".into())
        );
    }
    fn listed_closed(state: &State) -> bool {
        state.pick.is_none()
    }

    #[test]
    fn an_argument_list_filters_by_the_prompt_and_runs_the_choice() {
        let mut ui = state();
        let names = [
            "GLM 5.3 Flash",
            "MiMo V2.6 Flash",
            "MiMo V2.6 Pro [EXPENSIVE]",
        ];
        ui.offer("profile", "", items(&names, "MiMo V2.6 Flash"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(
            listed(&ui),
            [
                "    GLM 5.3 Flash",
                "› * MiMo V2.6 Flash",
                "    MiMo V2.6 Pro [EXPENSIVE]",
                "3/3"
            ],
            "the current one is chosen first"
        );
        // Spaces belong to the argument; up and down stop at the ends.
        press(&mut ui, "mimo v");
        arrow(&mut ui, Code::Down);
        arrow(&mut ui, Code::Down);
        control(&mut ui, 'p');
        control(&mut ui, 'n');
        assert_eq!(
            press(&mut ui, "\r"),
            Action::Run(Command {
                name: "profile",
                arg: Some("MiMo V2.6 Pro [EXPENSIVE]".into())
            })
        );
        assert_eq!(ui.prompt.text, "");
        // Backspacing into the command closes it; Ctrl-C closes it too.
        ui.offer("effort", "", items(&["low", "high"], "high"));
        press(&mut ui, "\x08");
        assert!(listed_closed(&ui));
        ui.offer("effort", "h", items(&["low", "high"], ""));
        assert_eq!(control(&mut ui, 'c'), Action::None);
        assert!(listed_closed(&ui));
        assert_eq!(ui.prompt.text, "/effort h");
        // A paste filters as typing does; with no match, Enter sends what
        // was typed, as the command it is.
        ui.offer("effort", "", items(&["low", "high"], ""));
        ui.paste(Some("zz"));
        assert_eq!(listed(&ui), ["0/2"]);
        assert!(matches!(press(&mut ui, "\r"), Action::Run(_)));
        assert!(listed_closed(&ui));
        // The list fits a short terminal and leaves the prompt in view.
        ui.offer("effort", "", items(&["low", "high"], ""));
        let (live, row, _) = ui.input(4);
        assert!(live.len() <= 4);
        assert!(texts(&live)[row].starts_with("/effort"));
    }

    #[test]
    fn a_costly_command_waits_for_yes() {
        let mut ui = state();
        let command = Command {
            name: "profile",
            arg: Some("far".into()),
        };
        ui.offer("profile", "", items(&["far"], ""));
        ui.confirm("profile far: re-reads ~1000 tokens".into(), command);
        assert!(listed_closed(&ui), "the question replaces the list");
        let (live, _, _) = ui.input(10);
        let shown = texts(&live);
        // The question takes the strip above the input, which keeps its rows.
        assert_eq!(
            shown[..2],
            [
                "? profile far: re-reads ~1000 tokens",
                "y goes ahead · n or esc keeps things as they are"
            ]
        );
        assert_eq!(shown[2], rule(&ui), "the input stays, its rule below");
        // Other keys and pastes do nothing; n, Esc, or Ctrl-C drop it.
        assert_eq!(press(&mut ui, "x"), Action::None);
        ui.paste(Some("y"));
        assert_eq!(ui.prompt.text, "/profile ");
        assert_eq!(press(&mut ui, "n"), Action::None);
        assert_eq!(ui.confirm, None);
        assert_eq!(press(&mut ui, "n"), Action::None, "the prompt again");
        for no in ["\x1b", "n"] {
            let command = Command {
                name: "profile",
                arg: Some("far".into()),
            };
            ui.confirm("costs".into(), command);
            press(&mut ui, no);
            assert_eq!(ui.confirm, None);
        }
        let command = Command {
            name: "profile",
            arg: Some("far".into()),
        };
        ui.confirm("costs".into(), command);
        let Action::Confirmed(command) = press(&mut ui, "y") else {
            panic!("y goes ahead");
        };
        assert_eq!(command.arg.as_deref(), Some("far"));
    }

    #[test]
    fn tab_on_a_snippet_word_replaces_it_and_leaves_other_tabs_alone() {
        let tmp = crate::test_support::tempdir();
        std::fs::write(tmp.path().join("review.md"), "review it\n").unwrap();
        std::fs::write(tmp.path().join("review.txt"), "text").unwrap();
        let mut ui = state();
        ui.meta.snippets = vec![tmp.path().to_path_buf()];
        ui.meta.cwd = tmp.path().to_path_buf();
        // One match expands, the words around it stay.
        let tab = |ui: &mut State, keys: &str| {
            let Action::Snippet(start, path, room, runs) = press(ui, keys) else {
                panic!("expected one snippet");
            };
            let text = snippet::text(&path, room, runs, || panic!("not executable"));
            ui.insert(start, text);
        };
        tab(&mut ui, "please $review.m\t");
        assert_eq!(ui.prompt.text, "please review it");
        assert_eq!(ui.prompt.cursor, "please review it".len());
        // Several open a list, filtered by the word; Enter expands the
        // choice, Tab only fills in its name.
        ui.prompt.set(String::new());
        press(&mut ui, "see $review\t");
        let rows = listed(&ui);
        assert_eq!(rows.last().unwrap(), "2/2");
        assert!(
            rows[0].starts_with("›   review.md  "),
            "the file's path follows"
        );
        press(&mut ui, ".t");
        assert!(listed(&ui)[0].starts_with("›   review.txt"));
        super::tests::tab(&mut ui);
        assert_eq!(ui.prompt.text, "see $review.txt");
        ui.prompt.set("$".into());
        super::tests::tab(&mut ui);
        assert_eq!(
            listed(&ui).last().unwrap(),
            "2/2",
            "a bare `$` lists them all"
        );
        let Action::Snippet(start, path, _, _) = press(&mut ui, "\r") else {
            panic!("Enter expands the choice");
        };
        assert_eq!((start, path), (0, tmp.path().join("review.md")));
        // No match leaves the word, and that Tab takes no tab with it,
        // as a `/` line with no match does; a Tab outside a `$` word is
        // still a tab.
        ui.prompt.set(String::new());
        press(&mut ui, "$gone\t");
        assert_eq!(ui.prompt.text, "$gone");
        assert_eq!(ui.message, "");
        ui.prompt.set(String::new());
        press(&mut ui, "plain\t");
        assert_eq!(ui.prompt.text, "plain\t");
        // An unreadable path names its error in the message.
        ui.prompt.set(String::new());
        tab(&mut ui, "$./gone\t");
        assert_eq!(ui.prompt.text, "$./gone");
        assert_eq!(ui.message, "FileNotFound");
        ui.prompt.set(String::new());
    }

    #[test]
    fn reply_markdown_loses_its_markers_and_keeps_its_text() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "**bold** and `code`\n# Heading\n```\nraw **x**\n```\n".into(),
        });
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            ["bold and code", "# Heading", "```", "raw **x**", "```"]
        );
        assert_eq!(
            lines[0].0,
            [
                (Style::Bold, "bold".into()),
                (Style::Plain, " and ".into()),
                (Style::Accent, "code".into()),
            ]
        );
        // A heading keeps its `#`s, so its level is still there to read, and
        // the whole row carries the accent.
        assert_eq!(lines[1].0, [(Style::Accent, "# Heading".into())]);
        // The fence's own rows keep their backticks in the secondary color,
        // and its content is as the model wrote it, in the foreground one.
        assert_eq!(lines[2].0, [(Style::Secondary, "```".into())]);
        assert_eq!(lines[3].0, [(Style::Plain, "raw **x**".into())]);
        assert_eq!(lines[4].0, [(Style::Secondary, "```".into())]);
        // A fence left open ends with the message that opened it: the next
        // reply is plain text again.
        ui.update(Event::Text {
            content: "```\nstill code".into(),
        });
        say(
            &mut ui,
            Message::text(Role::Assistant, "```\nstill code".into()),
        );
        let open = ui.take();
        // The closing row never came, so the only rows are the opening one
        // and the code under it.
        assert_eq!(texts(&open), ["```", "still code"]);
        assert_eq!(open[1].0, [(Style::Plain, "still code".into())]);
        ui.update(Event::Text {
            content: "plain\n".into(),
        });
        let next = ui.tail();
        assert_eq!(texts(&next), ["plain"]);
        assert_eq!(next[0].0, [(Style::Plain, "plain".into())]);
    }

    #[test]
    fn a_reply_keeps_its_fence_rows_and_their_tag_one_to_one() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "```json\n{\"a\": 1}\n```\n".into(),
        });
        let rows = ui.take();
        assert_eq!(texts(&rows), ["```json", "{\"a\": 1}", "```"]);
        assert_eq!(
            rows[0].0,
            [
                (Style::Secondary, "```".into()),
                (Style::Plain, "json".into()),
            ],
            "the fence's backticks are secondary, its tag foreground"
        );
        assert_eq!(rows[1].0, [(Style::Plain, "{\"a\": 1}".into())]);
        assert_eq!(rows[2].0, [(Style::Secondary, "```".into())]);
        assert!(ui.tail().is_empty(), "the fence left nothing live");
    }

    #[test]
    fn streamed_text_commits_full_rows_and_keeps_one_live() {
        let mut ui = state();
        ui.width = 11;
        ui.update(Event::Text {
            content: "hello wor".into(),
        });
        assert!(ui.take().is_empty());
        ui.update(Event::Text {
            content: "ld and more\nnext is a ".into(),
        });
        // The row is complete but still held: the row under it could underline
        // it into a heading, so it is drawn as the live row it is.
        assert!(ui.take().is_empty());
        assert_eq!(
            texts(&ui.tail()),
            ["hello worl", "d and more", "next is a "]
        );
        ui.update(Event::Text {
            content: "longer row".into(),
        });
        let live = ui.tail();
        assert_eq!(
            texts(&live[..4]),
            ["hello worl", "d and more", "next is a ", "longer row"]
        );
        let mut message = Message::text(Role::Assistant, "hello world and more\nnext".into());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"seq 4","description":"print 1..4"}"#.into(),
        ));
        say(&mut ui, message);
        assert_eq!(
            texts(&ui.take()),
            ["hello world and more", "next is a longer row"],
            "streamed text is not printed twice"
        );
        ui.width = 40;
        assert_eq!(
            texts(&ui.tail()),
            ["", "⢄ print 1..4  0s"],
            "a running call is a block of its own, set apart from the text"
        );
        assert_eq!(
            texts(&ui.input(10).0)[..2],
            ["", rule(&ui).as_str()],
            "the rule sets the prompt apart"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-3.bin".into()),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        let text = "exit 0\n\na\nb\nc\nd\n".into();
        say(&mut ui, Message::tool("one".into(), result, text));
        let lines = ui.take();
        assert_eq!(
            texts(&lines),
            ["", "$ print 1..4"],
            "`$` leads, then the description; no output is printed"
        );
        assert!(
            lines[1]
                .0
                .iter()
                .all(|(style, _)| *style == Style::Secondary),
            "success is quiet: all of it in secondary"
        );
        say(&mut ui, Message::text(Role::Assistant, String::new()));
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls.push(ToolCall::shell(
            "two".into(),
            format!(
                r#"{{"command":"false","description":"{}"}}"#,
                "x".repeat(80)
            ),
        ));
        say(&mut ui, call);
        let failed = ToolResult {
            exit_code: Some(1),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        ui.width = 30;
        say(
            &mut ui,
            Message::tool("two".into(), failed, "exit 1".into()),
        );
        let lines = ui.take();
        let shown = texts(&lines);
        assert_eq!(shown, [format!("$ {}  exit 1", "x".repeat(80))]);
        assert_eq!(
            lines.last().unwrap().0.last().unwrap(),
            &(Style::Accent, "exit 1".into())
        );
        // Thinking is never shown; the turn's end line follows directly.
        ui.update(Event::Reasoning {
            content: "hmm".into(),
            elapsed_ms: 123_400,
        });
        assert_eq!(ui.activity, Some("thinking"));
        assert!(ui.take().is_empty());
        ui.width = 34;
        finish(&mut ui, Err(Error::new("Cancelled")), 0);
        let lines = ui.take();
        // The end of the turn is a row the user reads: the calls above it
        // fold into one row, and the end line follows it.
        assert_eq!(lines.len(), 2, "{:?}", texts(&lines));
        assert!(
            texts(&lines)[0].starts_with("▸ 2 calls · x"),
            "{:?}",
            texts(&lines)[0]
        );
        assert_eq!(texts(&lines)[1], "cancelled · 0.0s");
        assert!(
            (lines[1].0.iter()).all(|(style, _)| *style == Style::Secondary),
            "a record, so all of it is secondary"
        );
        assert_eq!(ui.activity, None);
    }

    #[test]
    fn a_running_call_keeps_the_row_and_names_its_tool() {
        let mut ui = state();
        ui.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.update(Event::Generating);
        // The attempt record ends the model's phase before its calls arrive.
        attempt(&mut ui, Attempt::default());
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        let rows = texts(&ui.tail());
        assert!(rows.iter().any(|row| row == "⢄ list  0s"), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("thinking")), "{rows:?}");
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
        say(
            &mut ui,
            Message::tool(
                "one".into(),
                ToolResult::new(crate::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().is_none(), "the batch's last result ends the row");
    }

    #[test]
    fn a_child_call_reads_agenting_over_any_other_call() {
        let mut ui = state();
        ui.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.update(Event::Generating);
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        reply.tool_calls.push(ToolCall {
            id: "two".into(),
            function: Function {
                name: "agent".into(),
                arguments: r#"{"wait":["kid"]}"#.into(),
            },
            ..ToolCall::default()
        });
        say(&mut ui, reply);
        assert!(ui.phase().unwrap().contains("agenting"), "{:?}", ui.phase());
        // The child's result leaves the shell call, which names itself.
        say(
            &mut ui,
            Message::tool(
                "two".into(),
                ToolResult::new(crate::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().unwrap().contains("tooling"), "{:?}", ui.phase());
    }

    #[test]
    fn one_blank_line_separates_turns_prompts_and_activity() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        assert!(ui.top_rule().text().contains("⢄ requested 0s"));
        ui.user("go");
        for (event, label) in [
            (Event::Requested, "requested"),
            (Event::Generating, "generating"),
        ] {
            ui.update(event);
            // The phase is the top rule's, never a row of its own above it.
            assert!(ui.top_rule().text().contains(&format!("⢄ {label} 0s")));
            let (below, _, _) = ui.input(20);
            assert_eq!(below[1], ui.top_rule());
            assert_eq!(below[2].text(), "");
        }
        assert_eq!(texts(&ui.take()), ["go"]);
        assert!(ui.top_rule().text().contains("⢄ generating 0s"));
        ui.activity = None;
        ui.model_stopped();
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        assert_eq!(texts(&ui.take()), ["", "done"]);
        let rule = rule(&ui);
        assert_eq!(texts(&ui.input(20).0)[..2], ["", rule.as_str()]);
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["", "again"]);
    }

    #[test]
    fn the_spinner_turns_as_the_turns_time_runs() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        // The spinner stands four cells into the top rule: one past the rule
        // cells and the space that sets it off from them.
        let row = |ui: &State| ui.top_rule().text();
        let mut frames = Vec::new();
        for _ in 0..9 {
            frames.push(row(&ui).chars().nth(4).unwrap());
            ui.clock.advance(Duration::from_millis(80));
        }
        assert_eq!(frames, ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠', '⢄', '⢂']);
        // The redraw key moves with the spinner, and with the seconds.
        assert_eq!(ui.tick(), Some((0, 9)));
        ui.clock.advance(Duration::from_millis(300));
        assert_eq!(ui.tick(), Some((1, 12)));
        ui.clock.advance(Duration::from_millis(10));
        assert_eq!(ui.tick(), Some((1, 12)), "no redraw between steps");
        ui.clock.advance(Duration::from_millis(60));
        assert_eq!(ui.tick(), Some((1, 13)));
        assert!(row(&ui).starts_with("─── ⡠ requested 1s "), "{}", row(&ui));
    }

    #[test]
    fn a_narrow_rule_gives_up_the_word_before_the_clock() {
        let mut ui = state();
        ui.width = 60;
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.clock.advance(Duration::from_secs(75));
        // The row holds the spinner, the word, and the clock.
        assert!(ui.top_rule().text().contains("⡠ requested 1m15s"));
        // The word goes first, and the clock stays.
        ui.width = 21;
        let rule = ui.top_rule().text();
        assert!(rule.contains("⡠ 1m15s"), "{rule:?}");
        assert!(!rule.contains("requested"), "{rule:?}");
        assert_eq!(columns(&rule), ui.limit(), "the row is still filled");
        // Then the clock: the spinner is what is left.
        ui.width = 12;
        let rule = ui.top_rule().text();
        assert!(rule.contains('⡠'), "{rule:?}");
        assert!(!rule.contains("1m15s"), "{rule:?}");
        assert_eq!(columns(&rule), ui.limit(), "the row is still filled");
    }

    #[test]
    fn requested_changes_to_generating_and_stays_visible_through_text() {
        let mut ui = state();
        ui.width = 60;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        assert!(ui.phase().is_none(), "a busy turn is not a model request");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⢄ requested 0s");
        ui.clock.advance(Duration::from_secs(1));
        ui.update(Event::Generating);
        ui.update(Event::Reasoning {
            content: "hidden thought".into(),
            elapsed_ms: 1000,
        });
        assert_eq!(ui.phase().unwrap(), "⡐ generating 1s");
        assert!(
            ui.take().is_empty(),
            "reasoning never enters the transcript"
        );
        ui.update(Event::Text {
            content: "the answer".into(),
        });
        let rows = texts(&ui.tail());
        assert!(rows.iter().any(|row| row == "the answer"));
        assert!(ui.top_rule().text().contains("⡐ generating 1s"));
        attempt(&mut ui, Attempt::default());
        assert!(ui.phase().is_none());
        say(&mut ui, Message::text(Role::Assistant, "the answer".into()));
        assert_eq!(texts(&ui.take()), ["the answer"]);
        // Replay never reconstructs a request from reasoning or a busy turn.
        let mut ui = state();
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.reasoning = Some("hidden thought".into());
        replay(&mut ui, &[message]);
        assert_eq!(texts(&ui.take()), ["answer"]);
        assert!(ui.phase().is_none());
    }

    #[test]
    fn tool_only_generation_turns_into_tooling_and_never_survives_a_retry() {
        let mut ui = state();
        begin(&mut ui);
        ui.update(Event::Requested);
        ui.update(Event::Generating); // Tool arguments, without any text/reasoning.
        assert!(ui.phase().unwrap().contains("generating"));
        attempt(&mut ui, Attempt::default());
        assert!(ui.phase().is_none());
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"ls","description":"list"}"#.into(),
        ));
        say(&mut ui, reply);
        assert!(ui.phase().unwrap().contains("tooling"));
        assert!(texts(&ui.tail()).iter().any(|row| row == "⢄ list  0s"));
        say(
            &mut ui,
            Message::tool(
                "one".into(),
                ToolResult::new(crate::conversation::Status::Exited),
                String::new(),
            ),
        );
        assert!(ui.phase().is_none(), "the batch's last result ends the row");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
        attempt(
            &mut ui,
            Attempt {
                retry_ms: Some(500),
                ..Attempt::default()
            },
        );
        ui.clock.advance(Duration::from_millis(500));
        assert!(ui.phase().is_none(), "retry delay is not generation");
        ui.update(Event::Requested);
        assert!(ui.phase().unwrap().contains("requested"));
    }

    #[test]
    fn request_activity_does_not_survive_cancellation_completion_or_reset() {
        for end in 0..5 {
            let mut ui = state();
            begin(&mut ui);
            ui.update(Event::Requested);
            ui.update(Event::Generating);
            match end {
                0 => {
                    ui.activity = Some("cancelling");
                    ui.model_stopped();
                }
                1 => {
                    ui.activity = Some("interrupting");
                    ui.model_stopped();
                }
                2 => finish(&mut ui, Ok(Outcome::Completed), 0),
                3 => ui.update(Event::Reset),
                4 => ui.select(),
                _ => unreachable!(),
            }
            assert!(ui.phase().is_none());
            ui.update(Event::Generating);
            assert!(
                ui.phase().is_none(),
                "late output cannot revive a stopped request"
            );
        }
    }

    #[test]
    fn one_blank_line_sets_a_call_block_apart_from_the_reply_text() {
        let mut ui = state();
        ui.width = 60;
        let mut reply = Message::text(Role::Assistant, "looking".into());
        for id in ["one", "two"] {
            reply.tool_calls.push(ToolCall::shell(
                id.into(),
                r#"{"command":"true","description":"run"}"#.into(),
            ));
        }
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        let messages = [
            Message::text(Role::User, "go".into()),
            reply,
            Message::tool("one".into(), result(), "exit 0".into()),
            Message::tool("two".into(), result(), "exit 0".into()),
            Message::text(Role::Assistant, "done".into()),
        ];
        replay(&mut ui, &messages);
        assert_eq!(
            texts(&ui.take()),
            [
                "go",
                "",
                "looking",
                "",
                "▸ 2 calls · 1.2s · run",
                "",
                "done"
            ],
            "a block of calls is set apart from the text on either side"
        );
        // A call block still ends the turn with nothing after it.
        let mut ui = state();
        ui.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true"}"#.into(),
        ));
        replay(&mut ui, &[Message::text(Role::User, "go".into()), reply]);
        assert_eq!(
            texts(&ui.take()),
            ["go", "", "$ true  no result: it may have run"],
            "a call is separated from the user message"
        );
    }

    #[test]
    fn a_block_of_calls_folds_into_one_row_and_a_click_opens_it() {
        let mut ui = state();
        ui.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["one", "two"] {
            reply.tool_calls.push(ToolCall::shell(
                id.into(),
                r#"{"command":"true","description":"run"}"#.into(),
            ));
        }
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        let messages = [
            Message::text(Role::User, "go".into()),
            reply,
            Message::tool("one".into(), result(), "exit 0".into()),
            Message::tool("two".into(), result(), "exit 0".into()),
            Message::text(Role::Assistant, "done".into()),
        ];
        let records: Vec<Record> = (messages.iter().cloned())
            .map(|message| Record::Message { message })
            .collect();
        // A session opens with the transcript read once, as the view reads
        // it: the row a folded block folds into is the one a click acts on.
        replay(&mut ui, &messages);
        let folded = "▸ 2 calls · 1.2s · run";
        assert_eq!(texts(&ui.take()), ["go", "", folded, "", "done"]);
        assert_eq!(texts(&ui.fold(&records)), ["go", "", folded, "", "done"]);
        // The row a click lands on opens the block again: the rows it showed
        // come back under it, and its arrow turns over.
        assert_eq!(ui.row_click(folded), Action::Relay);
        let opened = "▾ 2 calls · 1.2s · run";
        assert_eq!(
            texts(&ui.fold(&records)),
            ["go", "", opened, "$ run  0.6s", "$ run  0.6s", "", "done"],
            "opening it shows the rows it folded"
        );
        // The opened row folds it again, and a row that folds nothing does
        // what a row of the transcript does.
        assert_eq!(ui.row_click(opened), Action::Relay);
        assert_eq!(texts(&ui.fold(&records)), ["go", "", folded, "", "done"]);
        assert_eq!(ui.row_click("$ run"), Action::None);
    }

    #[test]
    fn a_folding_block_takes_back_the_rows_the_screen_shows() {
        let mut ui = state();
        ui.width = 60;
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["one", "two"] {
            reply.tool_calls.push(ToolCall::shell(
                id.into(),
                r#"{"command":"true","description":"run"}"#.into(),
            ));
        }
        say(&mut ui, Message::text(Role::User, "go".into()));
        say(&mut ui, reply);
        let result = || ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(600),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        for id in ["one", "two"] {
            say(&mut ui, Message::tool(id.into(), result(), "exit 0".into()));
        }
        // No row the user reads follows the calls yet: they stand, and the
        // view has nothing to take back.
        assert_eq!(
            texts(&ui.take()),
            ["go", "", "$ run  0.6s", "$ run  0.6s"],
            "the rows stand while nothing the user reads follows them"
        );
        assert_eq!(ui.take_retract(), 0);
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        // The reply folds them: the rows the screen shows go back, and the one
        // row that counts them takes their place.
        assert_eq!(texts(&ui.take()), ["▸ 2 calls · 1.2s · run", "", "done"]);
        assert_eq!(ui.take_retract(), 2);
        assert_eq!(ui.take_retract(), 0, "once");
    }

    #[test]
    fn thinking_between_calls_reads_in_their_block() {
        let mut ui = state();
        ui.width = 60;
        let reasoning = |output_ms, answer_ms| Attempt {
            usage: Some(Usage {
                prompt_tokens: 900,
                completion_tokens: 40,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: Some(30),
                cost_usd: None,
            }),
            output_ms: Some(output_ms),
            answer_ms: Some(answer_ms),
            ..Attempt::default()
        };
        say(&mut ui, Message::text(Role::User, "go".into()));
        attempt(&mut ui, reasoning([120, 5_000], [4_120, 5_000]));
        assert_eq!(texts(&ui.take()), ["go", "", "Thinking 4s"]);
        // Reasoning that took under a second is a burst, not a section.
        attempt(&mut ui, reasoning([100, 900], [600, 900]));
        assert!(ui.take().is_empty(), "a burst of thinking says nothing");
        // Thinking between calls is part of their block, and folds with it.
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true","description":"run"}"#.into(),
        ));
        say(&mut ui, reply);
        let result = ToolResult {
            exit_code: Some(0),
            elapsed_ms: Some(100),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ run  0.1s"]);
        say(&mut ui, Message::text(Role::Assistant, "done".into()));
        assert_eq!(texts(&ui.take()), ["▸ 1 call · 0.1s · run", "", "done"]);
    }

    #[test]
    fn only_running_calls_have_an_animated_spinner() {
        let mut ui = state();
        ui.width = 60;
        ui.since = Some(ui.clock.now());
        for (id, tool) in [("one", "shell"), ("two", "mcp"), ("three", "agent")] {
            ui.calls.push(Call {
                id: id.into(),
                description: "run".into(),
                command: "true".into(),
                input: None,
                output: None,
                view: false,
                tool,
                since: ui.clock.now(),
            });
        }
        assert_eq!(
            texts(&ui.tail())[..3],
            ["⢄ run  0s", "⢄ mcp run  0s", "⢄ agent run  0s"]
        );
        for width in 2..=24 {
            ui.width = width;
            for prefix in ["⢄ ", "$ "] {
                assert_eq!(
                    ui.call(&ui.calls[0], None, prefix).text(),
                    format!("{prefix}run")
                );
            }
        }
        ui.width = 60;
        ui.clock.advance(Duration::from_millis(125));
        assert_eq!(ui.tick(), Some((0, 1)));
        assert_eq!(
            texts(&ui.tail())[..3],
            ["⢂ run  0s", "⢂ mcp run  0s", "⢂ agent run  0s"]
        );
        let result = ToolResult {
            exit_code: Some(0),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ run"]);
        assert_eq!(texts(&ui.tail())[..2], ["⢂ mcp run  0s", "⢂ agent run  0s"]);
        ui.unanswered();
        assert_eq!(
            texts(&ui.take()),
            [
                "$ mcp run  no result: it may have run",
                "$ agent run  no result: it may have run"
            ]
        );
    }

    #[test]
    fn call_lines_keep_tabs_wide_text_and_controls_safe_without_width_dependent_spacing() {
        let mut ui = state();
        ui.meta.described = false;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"true"}"#.into(),
        ));
        say(&mut ui, message);
        for text in ["a\tb", "a中b", "a\x1bb", "a\u{202e}b"] {
            ui.calls[0].command = text.into();
            for width in 2..=24 {
                ui.width = width;
                for prefix in ["⢄ ", "$ "] {
                    let line = ui.call(&ui.calls[0], None, prefix);
                    assert_eq!(line.text(), format!("{prefix}{}", safe(text)));
                    assert!(!line.text().contains(crate::text::moves));
                }
            }
        }
        ui.width = 60;
        ui.calls[0].command = "a\x1bb".into();
        assert_eq!(ui.call(&ui.calls[0], None, "⢄ ").text(), "⢄ a\\u{1b}b");
    }

    #[test]
    fn literal_commands_are_shown_when_descriptions_are_off() {
        let mut ui = state();
        ui.meta.described = false;
        ui.width = 40;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"for w in top\ndo echo w\ndone","description":"hidden"}"#.into(),
        ));
        say(&mut ui, message);
        let live = ui.tail();
        assert_eq!(
            texts(&live)[0],
            "⢄ for w in top …  0s",
            "a literal command shows its first line, never the description"
        );
        let result = ToolResult {
            exit_code: Some(0),
            artifact: Some("tool-1.bin".into()),
            ..ToolResult::new(crate::conversation::Status::Exited)
        };
        say(
            &mut ui,
            Message::tool("one".into(), result, "exit 0\n\nw\n".into()),
        );
        assert_eq!(texts(&ui.take()), ["$ for w in top …"]);
    }

    #[test]
    fn a_call_wider_than_the_terminal_wraps_instead_of_being_cut() {
        let mut ui = state();
        ui.meta.described = false;
        ui.width = 20;
        let mut message = Message::text(Role::Assistant, String::new());
        message.tool_calls.push(ToolCall::shell(
            "one".into(),
            r#"{"command":"git commit -m 'fix the long thing'","description":"hidden"}"#.into(),
        ));
        say(&mut ui, message);
        let live = ui.tail();
        assert_eq!(
            texts(&live)[..3],
            ["⢄ git commit -m 'fi", "x the long thing'  ", "0s"],
            "live screen rows have no injected indentation or metadata row"
        );
    }

    #[test]
    fn finished_tool_logs_are_single_lines_at_every_screen_width() {
        for width in [1, 2, 20, 40, 80] {
            for tool in ["shell", "mcp", "agent"] {
                let mut ui = state();
                ui.width = width;
                let call = Call {
                    id: "one".into(),
                    tool,
                    description:
                        "Check phase-event transport compatibility and tool-output detection."
                            .into(),
                    command: "true".into(),
                    input: None,
                    output: None,
                    view: false,
                    since: ui.clock.now(),
                };
                let result = ToolResult {
                    exit_code: Some(0),
                    elapsed_ms: Some(100),
                    ..ToolResult::new(crate::conversation::Status::Exited)
                };
                ui.result(&call, &Message::tool("one".into(), result, String::new()));
                let label = if tool == "shell" {
                    String::new()
                } else {
                    format!("{tool} ")
                };
                assert_eq!(
                    texts(&ui.take()),
                    [format!("$ {label}{}  0.1s", call.description)]
                );
                ui.calls.push(call);
                ui.unanswered();
                assert_eq!(
                    texts(&ui.take()),
                    [format!(
                        "$ {label}Check phase-event transport compatibility and tool-output detection.  no result: it may have run"
                    )]
                );
            }
        }
    }

    #[test]
    fn an_approval_key_counts_only_after_a_quiet_guard() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let key = |ch| Input::Key(Key::new(Code::Char(ch)));
        let mut ui = state();
        let call = Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "true".into(),
            description: String::new(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        });
        ui.ask(&call, None, WHY, at(0));
        let answer = |ui: &mut State, input: &Input, ms| match ui.answer(input, at(ms)) {
            Action::Answer {
                run: 0,
                id: 0,
                choice,
            } => Some(choice),
            Action::None => None,
            other => panic!("unexpected action: {other:?}"),
        };
        // Too soon: typing meant for the prompt does not answer.
        assert_eq!(answer(&mut ui, &key('y'), 399), None);
        // Each input restarts the guard, a paste too; a modifier never
        // answers, nor do other keys.
        assert_eq!(answer(&mut ui, &key('n'), 700), None);
        let paste = Input::Paste(Some("y".into()));
        assert_eq!(answer(&mut ui, &paste, 1100), None);
        assert_eq!(answer(&mut ui, &key('x'), 5000), None);
        let alt = Input::Key(Key {
            alt: true,
            ..Key::new(Code::Char('y'))
        });
        assert_eq!(answer(&mut ui, &alt, 9000), None);
        assert_eq!(answer(&mut ui, &key('y'), 9399), None);
        assert!(ui.asking());
        assert_eq!(answer(&mut ui, &key('n'), 9799), Some(Approval::Deny));
        assert!(!ui.asking(), "answered once");
        ui.ask(&call, None, WHY, at(0));
        assert!(matches!(
            ui.answer(&key('y'), at(400)),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        // Cancel and quit need no wait.
        let control = |ch| {
            Input::Key(Key {
                control: true,
                ..Key::new(Code::Char(ch))
            })
        };
        ui.ask(&call, None, WHY, at(0));
        let esc = Input::Key(Key::new(Code::Esc));
        assert!(matches!(ui.answer(&esc, at(1)), Action::Cancel));
        assert!(matches!(ui.answer(&control('c'), at(1)), Action::Cancel));
        assert!(matches!(ui.answer(&control('d'), at(1)), Action::Quit));
        // Pure display returns the original target; only the authority can
        // decide whether it remains answerable.
        assert!(matches!(
            ui.answer(&key('y'), at(400)),
            Action::Answer { run: 0, id: 0, .. }
        ));
    }

    /// A call whose command holds a secret, for the notification tests.
    fn secret_call() -> Request {
        Request::Shell(ShellCall {
            tool_call_id: "one".into(),
            command: "curl -H 'token: synthetic-secret'".into(),
            description: String::new(),
            environment: environment(&["/bin/sh", "-c"]),
            timeout: 1,
            input: None,
            output: None,
            view: false,
        })
    }

    #[test]
    fn each_approval_notifies_once_and_never_names_the_command() {
        let call = secret_call();
        let asked = |meta: Meta, times: usize| {
            let mut ui = State::new(meta, Clock::test(None));
            let mut written = Vec::new();
            for _ in 0..times {
                ui.ask(&call, None, WHY, Instant::now());
                written.push(ui.take_notification());
                ui.answered();
            }
            assert_eq!(ui.take_notification(), "", "written once");
            written
        };
        let meta = |name: Option<&str>, tmux| Meta {
            notify: true,
            id: "abcd1234".into(),
            name: name.map(Into::into),
            tmux,
            ..Meta::default()
        };
        let osc = "\x1b]777;notify;lh;approval waiting (abcd1234)\x07";
        assert_eq!(asked(meta(None, false), 2), vec![format!("\x07{osc}"); 2]);
        // A named session is named; tmux passes the notification on only
        // wrapped, with each escape doubled.
        assert_eq!(
            asked(meta(Some("parser"), false), 1),
            ["\x07\x1b]777;notify;lh;approval waiting (parser)\x07"]
        );
        // A name cannot end the body early: no extra `;`, and ESC and BEL
        // come out as escapes, so the sequence has one BEL, its own.
        assert_eq!(
            asked(meta(Some("a;b\x1b\x07c"), false), 1),
            ["\x07\x1b]777;notify;lh;approval waiting (a,b\\u{1b}\\u{7}c)\x07"]
        );
        assert_eq!(
            asked(meta(None, true), 1),
            ["\x07\x1bPtmux;\x1b\x1b]777;notify;lh;approval waiting (abcd1234)\x07\x1b\\"]
        );
        let all = asked(meta(None, true), 1).concat() + &asked(meta(None, false), 1).concat();
        assert!(!all.contains("curl") && !all.contains("secret"));
        // Off: nothing at all, not even the bell.
        let off = Meta {
            notify: false,
            ..meta(None, true)
        };
        assert_eq!(asked(off, 2), ["", ""]);
    }

    #[test]
    fn the_end_of_a_turn_notifies_once_unless_an_approval_waits() {
        let meta = |name: Option<&str>, tmux, notify| Meta {
            notify,
            id: "abcd1234".into(),
            name: name.map(Into::into),
            tmux,
            ..Meta::default()
        };
        let mut ui = State::new(meta(Some("parser"), false, true), Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1b]777;notify;lh;turn ended (parser)\x07"
        );
        assert_eq!(ui.take_notification(), "", "written once");
        // tmux passes the notification on only wrapped.
        let mut ui = State::new(meta(None, true, true), Clock::test(None));
        finish(&mut ui, Err(Error::new("WorkerFailed")), 1_000);
        assert_eq!(
            ui.take_notification(),
            "\x07\x1bPtmux;\x1b\x1b]777;notify;lh;turn ended (abcd1234)\x07\x1b\\"
        );
        // An approval announced itself already: its turn ends without a
        // second notification, and one answer later the next end does ring.
        let mut ui = State::new(meta(Some("parser"), false, true), Clock::test(None));
        ui.ask(&secret_call(), None, WHY, Instant::now());
        assert!(ui.take_notification().contains("approval waiting"));
        finish(&mut ui, Ok(Outcome::ApprovalRequired), 1_000);
        assert_eq!(ui.take_notification(), "");
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert!(ui.take_notification().contains("turn ended"));
        // Off: nothing at all, not even the bell.
        let mut ui = State::new(meta(Some("parser"), false, false), Clock::test(None));
        finish(&mut ui, Ok(Outcome::Completed), 1_000);
        assert_eq!(ui.take_notification(), "");
    }

    #[test]
    fn a_long_approval_wraps_under_its_own_rows_and_keeps_its_text() {
        let mut ui = state();
        ui.width = 20;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                // Plain text with a wide letter: kept as it is, never as
                // escape bytes; a newline starts a row that hangs under `? `.
                command: "echo \u{4e16}\u{754c}\nsecond line that is long".into(),
                description: String::new(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        let (live, _, _) = ui.input(40);
        let rows = texts(&live);
        let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        // The command's rows: the newline's row hangs, and a row longer than
        // the width wraps, still hanging.
        assert_eq!(
            rows[at..at + 3],
            [
                "? echo \u{4e16}\u{754c}",
                "  second line that ",
                "  is long"
            ]
        );
        // Every row of the question, before the screen's height decides how
        // many the strip shows: nothing is lost but the width's breaks, and
        // the keys are the last row of it.
        let all = texts(&ui.question_rows(19));
        assert_eq!(all[0], "? echo \u{4e16}\u{754c}");
        assert!(all.last().unwrap().starts_with("y runs it once"));
        let rebuilt: String = all[..(all.len() - 1)]
            .iter()
            .map(|row| {
                row.strip_prefix("? ")
                    .or_else(|| row.strip_prefix("  "))
                    .unwrap_or(row)
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(rebuilt.starts_with("echo \u{4e16}\u{754c}second line that is long"));
        assert!(rebuilt.contains("timeout 1s"));
        assert!(rebuilt.ends_with("no shell rule matches: ask"));
    }

    #[test]
    fn an_approval_shows_the_calls_description_above_its_details() {
        let shown = |described: bool, description: &str| {
            let mut ui = state();
            ui.meta.described = described;
            ui.ask(
                &Request::Shell(ShellCall {
                    tool_call_id: "one".into(),
                    command: "curl -H 'token: synthetic'".into(),
                    description: description.into(),
                    environment: environment(&["/bin/sh", "-c"]),
                    timeout: 1,
                    input: None,
                    output: None,
                    view: false,
                }),
                None,
                WHY,
                Instant::now(),
            );
            texts(&ui.question_rows(40))
        };
        // The command stays the first row, because an approval is about what
        // runs; the description says what it is for, escaped like any text.
        let rows = shown(true, "fetch the build log\x1b[2J");
        let command = rows.iter().position(|row| row.starts_with("? ")).unwrap();
        assert_eq!(
            rows[command..(command + 3)],
            [
                "? curl -H 'token: synthetic'",
                "  fetch the build log\\u{1b}[2J",
                "  timeout 1s",
            ]
        );
        // No description, or one the user does not read: no row either way.
        for rows in [shown(true, ""), shown(false, "fetch the build log")] {
            let command = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            assert_eq!(rows[command + 1].as_str(), "  timeout 1s");
        }
    }

    #[test]
    fn approvals_queue_in_order_and_name_the_child_that_asks() {
        let start = Instant::now();
        let mut ui = state();
        let call = |command: &str| {
            Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: command.into(),
                description: String::new(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            })
        };
        ui.ask(&call("first"), None, WHY, start);
        ui.ask(&call("second"), Some("w"), WHY, start);
        // The question and its details.
        let shown = |ui: &State| {
            let rows = texts(&ui.input(10).0);
            let at = rows.iter().position(|row| row.starts_with("? ")).unwrap();
            rows[at..at + 2].to_vec()
        };
        assert_eq!(shown(&ui)[0], "? first");
        let yes = Input::Key(Key::new(Code::Char('y')));
        let later = start + Duration::from_secs(1);
        assert!(matches!(
            ui.answer(&yes, later),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        // Present the next only after the authority call returns.
        ui.show(later);
        // The next waits its own guard, and says which child asks.
        assert_eq!(shown(&ui), ["? second", "  child w · timeout 1s"]);
        assert!(matches!(ui.answer(&yes, later), Action::None));
        let after = later + Duration::from_secs(1);
        assert!(matches!(
            ui.answer(&yes, after),
            Action::Answer {
                choice: Approval::AllowOnce,
                ..
            }
        ));
        assert!(!ui.asking());
    }

    #[test]
    fn output_is_escaped_and_approval_shows_exact_bytes() {
        let mut ui = state();
        ui.update(Event::Text {
            content: "a\x1b[2J\u{202e}b\tc\n".into(),
        });
        assert!(ui.take().is_empty(), "a text row waits for its next one");
        ui.flush();
        assert_eq!(texts(&ui.take()), ["a\\u{1b}[2J\\u{202e}b    c"]);
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "one".into(),
                command: "echo \x1b[2J\u{200b}\n\t".into(),
                description: String::new(),
                environment: environment(&["/bin/sh", "-c"]),
                timeout: 1,
                input: None,
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        assert!(
            ui.take().is_empty(),
            "the question stays out of the transcript"
        );
        let (live, row, _) = ui.input(10);
        // The command keeps its own newlines, escapes only what must be,
        // and its later rows hang under the `? `.
        assert_eq!(
            texts(&live[..5]),
            [
                "? echo \\u{1b}[2J\u{200b}",
                "      ",
                "  timeout 1s",
                "  no shell rule matches: ask",
                "y runs it once · n declines · esc cancels the turn",
            ]
        );
        assert_eq!(row, 6, "the caret stays on the prompt");
        ui.answered();
        assert!(ui.take().is_empty());
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        assert_eq!(
            texts(&live[..2]),
            ["", rule.as_str()],
            "no hint while the turn runs"
        );
        // Too tall for half the terminal: the strip keeps its first row and
        // its keys, and the transcript is left as it was.
        ui.answered();
        ui.height = 6;
        ui.ask(
            &Request::Shell(ShellCall {
                tool_call_id: "two".into(),
                command: "cat".into(),
                description: String::new(),
                environment: environment(&["ssh", "-T", "box 1"]),
                timeout: 1,
                input: Some(crate::executor::Input {
                    name: "list".into(),
                    bytes: 4,
                    file: std::sync::Arc::new(std::fs::File::open("/dev/null").unwrap()),
                }),
                output: None,
                view: false,
            }),
            None,
            WHY,
            Instant::now(),
        );
        assert!(
            ui.take().is_empty(),
            "a question never joins the transcript"
        );
        let (live, row, _) = ui.input(6);
        let shown = texts(&live);
        // The command, then the keys: the details between them are what a
        // screen this short gives up.
        assert_eq!(shown[0], "? cat", "{shown:?}");
        assert_eq!(
            shown[1], "y runs it once · n declines · esc cancels the turn",
            "{shown:?}"
        );
        assert_eq!(live[row].text(), "", "and the prompt keeps its row");
    }

    #[test]
    fn the_banner_is_the_first_rows_of_the_log() {
        // A screen with room opens on the logo, three rows tall, with the
        // program, the session and its launcher on the rows beside it.
        let mut ui = state();
        ui.meta.name = Some("parser".into());
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[Message::text(Role::User, "go".into())]);
        assert_eq!(
            texts(ui.head()),
            [
                "",
                "      \u{2584}\u{2588}    \u{2584}\u{2588}  lever harness v0.0.0",
                "    \u{2584}\u{2588}\u{2588}\u{2588}  \u{2584}\u{2588}\u{2588}\u{2588}  session parser \u{b7} k7m2x9qd",
                "  \u{2584}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}\u{2584}\u{2588}\u{2588}\u{2588}\u{2588}\u{2588}  environment bash -c",
                "",
            ]
        );
        assert_eq!(texts(&ui.take()), ["go"]);
        // An unnamed session shows its id alone, and the transcript's first
        // row is flush under the blank row the head carries.
        let mut ui = state();
        ui.meta.id = "k7m2x9qd".into();
        replay(&mut ui, &[]);
        assert_eq!(
            texts(ui.head())[2],
            "    \u{2584}\u{2588}\u{2588}\u{2588}  \u{2584}\u{2588}\u{2588}\u{2588}  session k7m2x9qd"
        );
        ui.user("again");
        assert_eq!(texts(&ui.take()), ["again"], "one blank row, not two");
    }
    #[test]
    fn a_small_screen_keeps_the_banner_on_one_row() {
        // The facts are the same; the name's glyphs are the logo, and one
        // row holds the program, the session and its launcher.
        let mut ui = state();
        ui.meta.name = Some("parser".into());
        ui.meta.id = "k7m2x9qd".into();
        // The name and launcher need 43 cells with the logo, the gap and the
        // two cells at each side; 42 keeps them on one row at the left edge.
        ui.width = 42;
        replay(&mut ui, &[]);
        assert_eq!(
            texts(ui.head()),
            [
                format!(
                    "{} \u{b7} parser \u{b7} k7m2x9qd \u{b7} environment bash -c",
                    crate::NAME
                ),
                String::new(),
            ]
        );
        // A screen too short shows it too, however wide it is.
        ui.width = 80;
        ui.height = 11;
        ui.banner();
        assert_eq!(
            texts(ui.head()),
            [
                format!(
                    "{} \u{b7} parser \u{b7} k7m2x9qd \u{b7} environment bash -c",
                    crate::NAME
                ),
                String::new(),
            ]
        );
    }

    /// Each row the frame draws fits the width it is drawn at, at the widths
    /// a terminal is used at: the rules are never shorter than what they
    /// carry, and no row runs past the edge.
    #[test]
    fn every_row_fits_the_width_it_is_drawn_at() {
        use crate::usage::Usage;
        let long = "a prompt long enough to wrap several times at forty columns, \
                    ending in one word that is far too long for any of them: \
                    supercalifragilisticexpialidocious-supercalifragilisticexpialidocious";
        for width in [40, 80, 120] {
            let mut ui = state();
            ui.width = width;
            ui.height = 24;
            ui.meta.name = Some("a session name long enough to ask for the badge's room".into());
            ui.meta.http = true;
            ui.meta.compact_at = Some(200_000);
            ui.message = "a status message that runs on, because an error's does".into();
            ui.usage.last = Some(Usage {
                prompt_tokens: 120_000,
                completion_tokens: 3_000,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            });
            ui.agents = vec![(
                "explore-the-repository-for-the-flag-never-read".into(),
                true,
            )];
            ui.scroll = 3;
            ui.prompt.text = long.into();
            ui.prompt.cursor = long.len();
            ui.user(long);
            ui.note("a note that is also long enough to need more than forty columns of room");
            ui.begin();
            ui.stream(Style::Plain, long);
            ui.stream(
                Style::Plain,
                "\n\n- a list row that runs on and on and on and on\n",
            );
            let fit = |rows: &[Line], what: &str| {
                for row in rows {
                    let text = row.text();
                    assert!(
                        columns(&text) <= width,
                        "{what} row {:?} is {} cells at {width}",
                        text,
                        columns(&text)
                    );
                }
            };
            fit(ui.head(), "head");
            fit(&ui.tail(), "tail");
            // A row stops one cell short of the edge, so the terminal never
            // wraps one by itself; a rule reaches exactly that far.
            assert_eq!(columns(&ui.top_rule().text()), ui.limit(), "top rule");
            assert_eq!(columns(&ui.bottom_rule().text()), ui.limit(), "bottom rule");
            let (rows, row, column) = ui.input(24);
            fit(&rows, "input");
            assert!(row < rows.len(), "the cursor's row is drawn");
            assert!(column < width, "the cursor is inside the frame");
            // The picker takes the same width, whatever it lists.
            let mut listed = state();
            listed.width = width;
            listed.height = 24;
            press(&mut listed, "/");
            let (rows, _, _) = listed.input(24);
            fit(&rows, "picker");
        }
    }

    #[test]
    fn live_area_fits_the_terminal_and_status_reports_usage() {
        let mut ui = state();
        ui.width = 20;
        ui.prompt.set("line\n".repeat(30));
        let (live, row, column) = ui.input(8);
        assert_eq!(live.len(), 8, "the cap, the rules, and the status line");
        assert_eq!((row, column), (5, 0), "the cursor's row is inside the cap");
        assert!(live.iter().all(|line| columns(&line.text()) < 20));
        ui.meta.compact_at = Some(10_000);
        ui.usage.add(
            Some(Usage {
                prompt_tokens: 1000,
                completion_tokens: 100,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: None,
            }),
            Some(0.0012),
        );
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · $0.001");
        // The name leaves the status line for the end of the bottom rule.
        ui.meta.name = Some("parser".into());
        assert_eq!(ui.status(80).text(), "fast · 1.1k/10k ctx · $0.001");
        let bottom = ui.bottom_rule().text();
        assert!(bottom.contains(" parser "), "{bottom}");
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(ui.status(9).text(), "1.1k/10k ", "no name on the line");
        ui.meta.name = None;
        ui.meta.head = "work high".into();
        ui.activity = Some("working");
        ui.meta.http = true;
        assert_eq!(
            ui.status(41).text(),
            "1.1k/10k ctx · $0.001 · HTTP allowed",
            "a narrow line drops the cost before the facts"
        );
        let status = ui.status(30);
        assert_eq!(status.text(), "1.1k/10k ctx · HTTP allowed");
        assert_eq!(status.0[1], (Style::Secondary, " · ".into()));
        assert_eq!(status.0[2], (Style::Accent, "HTTP allowed".into()));
        assert_eq!(ui.status(4).text(), "HTTP");

        ui.width = 80;
        ui.user("hi");
        let rate = |tokens, ms, measured| Rate {
            tokens,
            ms,
            measured,
        };
        let usage = |prompt_tokens, completion_tokens| Usage {
            prompt_tokens,
            completion_tokens,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        begin(&mut ui);
        // One decode rate measured over the stream, one the server's own.
        attempt(
            &mut ui,
            Attempt {
                usage: Some(usage(850, 5)),
                cost_usd_estimate: Some(0.00085),
                output_ms: Some([0, 1000]),
                timings: Some(Speed {
                    encode: Some(rate(800, 1000, false)),
                    decode: None,
                }),
                ..Attempt::default()
            },
        );
        attempt(
            &mut ui,
            Attempt {
                usage: Some(usage(0, 2495)),
                cost_usd_estimate: Some(0.005),
                timings: Some(Speed {
                    encode: None,
                    decode: Some(rate(4, 500, false)),
                }),
                ..Attempt::default()
            },
        );
        say(&mut ui, Message::text(Role::Assistant, "ok".into()));
        finish(&mut ui, Ok(Outcome::Completed), 3240);
        // No reply reported a cache read, so the part is left out entirely.
        let end = "3.2s · 850 in, 2.5k out · 800/s enc, ~5.3/s dec · $0.01";
        assert_eq!(texts(&ui.take()), ["hi", "", "ok", end]);
        // Only turns are set apart.
        ui.user("again");
        begin(&mut ui);
        finish(&mut ui, Err(Error::new("Timeout")), 75_000);
        let end = "failed: Timeout · 1m15s";
        assert_eq!(texts(&ui.take()), ["", "again", end]);
        // A reply's outer blank lines go; runs of them inside become one.
        ui.update(Event::Text {
            content: "\n\na\n\n\n\nb\n\n".into(),
        });
        // It reported no usage: context and cost are unknown.
        attempt(&mut ui, Attempt::default());
        say(&mut ui, Message::text(Role::Assistant, String::new()));
        assert_eq!(texts(&ui.take()), ["a", "", "b"]);
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        // A turn runs: the top rule's phase is the only hint, and the line
        // holds no key of its own.
        assert_eq!(ui.status(80).text(), "work high · HTTP allowed");
        ui.clock.advance(Duration::from_secs(75));
        ui.prompt.set(String::new());
        assert!(
            ui.tail().is_empty(),
            "the phase is the top rule's, not a row"
        );
        assert!(ui.top_rule().text().contains("⡠ requested 1m15s"));
        let (below, _, _) = ui.input(10);
        assert_eq!(below[2].text(), "", "the busy prompt is blank");
    }

    #[test]
    fn a_reported_cache_read_shows_in_the_end_of_turn_line() {
        let mut ui = state();
        let usage = Usage {
            prompt_tokens: 1000,
            completion_tokens: 100,
            cached_tokens: Some(700),
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        };
        let usage = Some(usage);
        attempt(
            &mut ui,
            Attempt {
                usage,
                ..Attempt::default()
            },
        );
        say(&mut ui, Message::text(Role::Assistant, "ok".into()));
        finish(&mut ui, Ok(Outcome::Completed), 1200);
        assert_eq!(
            texts(&ui.take()),
            ["ok", "1.2s · 1k in, 100 out, 70% cached"],
            "the cached part sits with the prompt it breaks down"
        );
    }

    #[test]
    fn ctrl_p_opens_the_commands_over_the_typed_text() {
        let mut ui = state();
        ui.prompt.set("look at this session".into());
        assert_eq!(control(&mut ui, 'p'), Action::None);
        // The text stays, and every command is listed: what is typed after
        // the key is what filters it, and nothing is typed yet.
        assert_eq!(ui.prompt.text, "look at this session");
        let rows = ui.listed().unwrap();
        // The count closes the list and says every command matches, and the
        // rows above it hold the ones its window fits.
        assert_eq!(
            rows.last().unwrap(),
            &format!("{}/{}", entries().count(), entries().count())
        );
        assert!(
            rows.iter().any(|row| row.contains("session [TEXT]")),
            "{rows:?}"
        );
    }

    #[test]
    fn the_palette_inserts_a_command_and_never_sends() {
        let mut ui = state();
        ui.prompt.set("look at ".into());
        control(&mut ui, 'p');
        // Typing after the key filters the list.
        ui.key(Key::new(Code::Char('s')));
        ui.key(Key::new(Code::Char('e')));
        let rows = ui.listed().unwrap();
        assert!(
            rows.iter().any(|row| row.contains("session [TEXT]")),
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("compact")), "{rows:?}");
        // Enter fills the prompt where the cursor is and never sends it: the
        // choice came from the model's list, not from the user's keyboard.
        assert_eq!(ui.key(Key::new(Code::Enter)), Action::None);
        assert_eq!(ui.prompt.text, "look at /session ");
        assert!(ui.pick.is_none());
    }

    #[test]
    fn ctrl_p_still_steps_a_list_that_is_open() {
        let mut ui = state();
        ui.prompt.set("/".into());
        ui.key(Key::new(Code::Char('n')));
        assert!(ui.pick.is_some(), "typing the slash opens the list");
        let chosen = |ui: &State| {
            (ui.listed().unwrap().iter())
                .position(|row| row.starts_with("\u{203a} "))
                .unwrap()
        };
        control(&mut ui, 'n');
        control(&mut ui, 'n');
        let low = chosen(&ui);
        // ctrl+p moves the choice up while a list is open, and does not
        // replace that list with the palette.
        assert_eq!(control(&mut ui, 'p'), Action::None);
        assert!(chosen(&ui) < low, "ctrl+p steps the list up");
        assert_eq!(ui.pick.as_ref().unwrap().kind, Kind::Command);
    }

    #[test]
    fn help_shows_the_keys_and_the_commands_in_two_columns() {
        let mut ui = state();
        ui.width = 100;
        ui.help();
        let rows = texts(&ui.take());
        // A heading, then the name and what it does on one row each.
        assert_eq!(rows[0], "keys");
        assert!(rows.contains(&"commands".to_string()));
        assert!(
            rows.iter()
                .any(|row| row.starts_with("enter ") && row.ends_with("queue for its next pause")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.starts_with("/remove ") && row.ends_with("then start a new one")),
            "{rows:?}"
        );
        assert!(rows.iter().all(|row| columns(row) < 100), "{rows:?}");
        // A narrow screen puts what a key does under it, losing nothing.
        ui.width = 24;
        ui.help();
        let narrow = texts(&ui.take());
        assert!(narrow.iter().any(|row| row == "/remove"), "{narrow:?}");
        assert!(
            narrow
                .iter()
                .any(|row| row.starts_with("  delete this session")),
            "{narrow:?}"
        );
        let joined = (narrow.join(" ").split_whitespace())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            joined.contains("its child sessions, then start a new one"),
            "{narrow:?}"
        );
    }

    #[test]
    fn a_switch_clears_the_old_views_status_and_list() {
        let mut ui = state();
        ui.message = "FileNotFound".into();
        ui.compacting = true;
        ui.pick = Some(Pick::new(Kind::Command, "/he", items(&["/help"], ""), "he"));
        ui.confirm("run it?".into(), parse("help").unwrap());
        ui.prompt.remember("a prompt of the old session");
        ui.prompt.set("a draft".into());
        ui.select();
        // Nothing of the old session's view: its error, its compaction, its
        // list, and its question.
        assert_eq!(ui.message, "");
        assert!(!ui.compacting);
        assert!(ui.pick.is_none());
        assert!(ui.confirm.is_none());
        // The draft stays, and the old session's prompt is not history here.
        assert_eq!(ui.prompt.text, "a draft");
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "a draft");
    }

    #[test]
    fn a_turn_another_view_runs_shows_as_running_until_it_ends() {
        let mut ui = state();
        ui.width = 60;
        // A followed `Started` with no `Done` is a turn another view runs,
        // timed from the clock the record carries.
        let started = |at_ms| Event::Record(Record::Started { at_ms });
        let done = || Event::Record(Record::done(&Ok(Outcome::Completed), 1000));
        ui.followed(started(ui.clock.wall_ms()));
        assert_eq!(ui.activity, Some("working"));
        assert!(ui.following);
        ui.clock.advance(Duration::from_secs(75));
        // The turn shows as work in the top rule, timed from its own record:
        // this view never saw the request it made.
        assert_eq!(ui.phase().unwrap(), "⡠ working 1m15s");
        ui.update(Event::Requested);
        assert_eq!(ui.phase().unwrap(), "⡠ requested 1m15s");
        // A record that does not end it leaves it running.
        say(&mut ui, Message::text(Role::Assistant, "hi".into()));
        assert!(ui.following);
        // Its own `Done` ends it, and so does a writer that died.
        ui.followed(done());
        assert_eq!(ui.activity, None);
        assert!(!ui.following);
        ui.followed(started(ui.clock.wall_ms()));
        assert!(ui.following);
        ui.unfollowed();
        assert_eq!(ui.activity, None);
        // A turn that ends in the same read never shows as running.
        ui.followed(started(ui.clock.wall_ms()));
        ui.followed(done());
        assert_eq!(ui.activity, None);
        assert!(!ui.following);
        // A log that ends in a `Started` shows it as running here too.
        let mut history = History::default();
        history.tail = [Record::Started {
            at_ms: ui.clock.wall_ms(),
        }]
        .into();
        ui.replay(&history);
        assert!(ui.following);
        assert_eq!(ui.activity, Some("working"));
        // A log that does not ends whatever was running.
        ui.replay(&History::default());
        assert!(!ui.following);
    }

    #[test]
    fn durations_cut_to_their_unit() {
        let at = |ms| Duration::from_millis(ms);
        assert_eq!(duration(at(59_960), true), "59.9s");
        assert_eq!(duration(at(59_960), false), "59s");
        assert_eq!(duration(at(75_000), true), "1m15s");
        assert_eq!(duration(at(3_725_000), false), "1h02m05s");
    }

    #[test]
    fn a_dropped_reply_says_so_and_its_retry_shows_whole() {
        let mut ui = state();
        ui.width = 40;
        ui.update(Event::Text {
            content: "half\n".into(),
        });
        ui.update(Event::Dropped);
        ui.update(Event::Text {
            content: "whole\n".into(),
        });
        say(&mut ui, Message::text(Role::Assistant, "whole".into()));
        assert_eq!(
            texts(&ui.take()),
            ["half", "dropped: the retry starts over", "whole"]
        );
    }
    #[test]
    fn thinking_left_out_is_noted_once_per_change() {
        let mut ui = state();
        for (unsent, live) in [(0, true), (1, true), (1, true), (2, false), (3, true)] {
            let attempt = Attempt {
                unsent_thinking: unsent,
                ..Attempt::default()
            };
            let body_sha256 = "0123456789abcdef".into();
            let record = Record::Attempt(Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256,
                ..attempt
            });
            // A replayed record sets the count without a note.
            ui.replaying = !live;
            ui.update(Event::Record(record));
            ui.replaying = false;
        }
        let notes: Vec<_> = (texts(&ui.take()).into_iter())
            .filter(|line| line.starts_with("thinking"))
            .collect();
        assert_eq!(
            notes,
            [
                "thinking from 1 reply is no longer sent",
                "thinking from 3 replies is no longer sent",
            ]
        );
    }
    #[test]
    fn a_compaction_is_a_turn_with_its_own_activity() {
        let mut ui = state();
        ui.user("hi");
        ui.take();
        ui.begin();
        ui.update(Event::Compacting);
        ui.update(Event::Text {
            content: "summary\n".into(),
        });
        assert_eq!(ui.activity, Some("compacting"), "text keeps the activity");
        ui.update(Event::Compacted {
            removed: 1,
            failure: Default::default(),
        });
        assert_eq!(ui.activity, Some("working"));
        assert_eq!(
            texts(&ui.take()),
            ["", COMPACTING, "summary", "compacted: 1 message removed"]
        );
    }

    #[test]
    fn failed_compaction_ends_activity_without_promising_rollback() {
        let mut ui = state();
        ui.begin();
        ui.update(Event::Compacting);
        ui.update(Event::Compacted {
            removed: 0,
            failure: crate::session::Failure {
                error: Some("IoError".into()),
                detail: Some("File too large".into()),
                at: None,
            },
        });
        assert!(!ui.compacting);
        assert_eq!(ui.activity, Some("working"));
        let rows = texts(&ui.take());
        assert!(rows.iter().any(|row| row == "compaction failed: IoError"));
        assert!(rows.iter().any(|row| row == "File too large"));
        assert!(!rows.iter().any(|row| row.contains("nothing changed")));
    }

    #[test]
    fn the_top_rule_counts_the_prompt_rows_out_of_sight() {
        let mut ui = state();
        ui.width = 60;
        ui.prompt.set("a\nb\nc\nd\ne\nf\ng\nh".into());
        let (rows, _, _) = ui.input(10);
        let rule = rows[1].text();
        assert_eq!(columns(&rule), ui.limit());
        assert!(
            rule.contains("─ \u{2191} 3 more ─"),
            "three rows above: {rule}"
        );
        assert!(rule.ends_with('─'), "the rule still ends the row: {rule}");
        // No prompt row stands for another: only text and the cursor's row.
        assert!(
            rows[2..5]
                .iter()
                .all(|row| !row.text().contains('\u{2191}'))
        );
        // A phase keeps a rule cell between it and the counts.
        ui.activity = Some("working");
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        let (rows, _, _) = ui.input(10);
        let rule = rows[1].text();
        let phase = ui.phase().expect("the turn's phase");
        assert!(
            rule.contains(&format!("─── {phase} ─")),
            "a rule cell stands between the phase and the count: {rule:?}"
        );
        assert!(rule.contains("↑ 3"), "{rule}");
    }

    #[test]
    fn a_count_keeps_the_middle_and_gives_up_its_word_on_a_tight_row() {
        /// The two rules of a frame whose prompt hides rows above and under
        /// the cursor, with the counts on them.
        fn counts(ui: &mut State) -> (String, String) {
            ui.activity = Some("working");
            ui.since = Some(ui.clock.now());
            ui.update(Event::Requested);
            ui.prompt
                .set((1..=12).map(|n| format!("line {n}\n")).collect());
            // A cursor in the middle of the prompt hides rows on both sides.
            ui.prompt.cursor = ui.prompt.text.len() / 2;
            let rows = texts(&ui.input(9).0);
            let find = |glyph: char| {
                rows.iter()
                    .find(|row| row.contains(glyph))
                    .cloned()
                    .unwrap_or_else(|| panic!("no count {glyph}: {rows:?}"))
            };
            (find('\u{2191}'), find('\u{2193}'))
        }
        let glyph = |row: &str, glyph: char| row.chars().position(|cell| cell == glyph);
        // A roomy row: the word stays, and both counts stand on the middle.
        let mut ui = state();
        ui.width = 80;
        ui.meta.name = Some("parser".into());
        let (above, below) = counts(&mut ui);
        assert!(above.contains("\u{2191} 3 more"), "{above:?}");
        let (x, y) = (
            glyph(&above, '\u{2191}').unwrap(),
            glyph(&below, '\u{2193}').unwrap(),
        );
        assert_eq!(x, y, "one column: {above:?} {below:?}");
        // The glyph is one cell into ` ↑ N more `, whose middle is the row's.
        assert_eq!(x - 1 + 5, ui.limit() / 2, "on the middle: {above:?}");
        // A name that needs the cells the word would take: both counts drop
        // it, give the name every one of its cells, and stay in one column.
        let mut ui = state();
        ui.width = 60;
        ui.meta.name = Some("interface-vs8keh-abc".into());
        let (above, below) = counts(&mut ui);
        assert!(!above.contains("more"), "{above:?}");
        assert!(!below.contains("more"), "{below:?}");
        assert!(below.contains("interface-vs8keh-abc"), "{below:?}");
        assert_eq!(
            glyph(&above, '\u{2191}'),
            glyph(&below, '\u{2193}'),
            "one column: {above:?} {below:?}"
        );
    }

    #[test]
    fn a_press_on_a_row_with_no_target_holds_what_the_drag_crosses() {
        let mut ui = state();
        ui.width = 40;
        ui.height = 10;
        ui.update(Event::Text {
            content: (0..4).map(|n| format!("row {n}\n")).collect(),
        });
        ui.take();
        // Nothing on a transcript row acts, so a drag there is the reader's;
        // the session's name does act, so a drag there is not.
        assert_eq!(ui.hit(2, 0, ui.height), None);
        // `at` gives the row first, then the column.
        let (row, column) = at(&ui, Click::Session);
        assert_eq!(
            ui.hit(column, row, ui.height),
            Some(Click::Session),
            "the name acts"
        );
        let press = Mouse {
            code: Code::Click,
            column: 0,
            row: 0,
        };
        let drag = Mouse {
            code: Code::Drag,
            column: 6,
            row: 2,
        };
        let release = Mouse {
            code: Code::Release,
            column: 6,
            row: 2,
        };
        // A drag and a release act on no row of the frame.
        assert_eq!(ui.mouse(&drag, ui.clock.now()), None);
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        assert!(ui.selection.is_none(), "a drag alone holds nothing");
        ui.hold(&press);
        ui.drag(&drag);
        assert_eq!(
            ui.selection,
            Some(Selection {
                start: (0, 0),
                end: (2, 6)
            })
        );
        // A release ends it, and the frame draws none of it again.
        assert_eq!(ui.mouse(&release, ui.clock.now()), None);
        let taken = ui.released();
        assert_eq!(
            taken,
            Some(Selection {
                start: (0, 0),
                end: (2, 6)
            })
        );
        assert!(ui.selection.is_none());
        assert_eq!(ui.released(), None, "the release is taken once");
    }

    #[test]
    fn a_count_moves_the_cursor_in_the_prompt_and_never_the_transcript() {
        let mut ui = state();
        ui.width = 60;
        ui.height = 10;
        ui.prompt
            .set((1..=12).map(|n| format!("line {n}\n")).collect::<String>());
        // The transcript is scrolled back, which the counts must leave alone.
        ui.scroll = 2;
        ui.scroll_max = 2;
        // The cursor at the end hides the rows above it: the top count is the
        // prompt's start.
        let top = at(&ui, Click::Jump(true));
        assert_eq!(click(&mut ui, top), None);
        assert_eq!(ui.prompt.cursor, 0, "the top count leaps to the start");
        assert_eq!(ui.scroll, 2, "the transcript stays where it was");
        // And the bottom count is the prompt's end.
        let bottom = at(&ui, Click::Jump(false));
        assert_eq!(click(&mut ui, bottom), None);
        assert_eq!(
            ui.prompt.cursor,
            ui.prompt.text.len(),
            "the bottom count leaps to the end"
        );
        assert_eq!(ui.scroll, 2, "the transcript stays where it was");
    }

    #[test]
    fn the_empty_prompt_shows_no_placeholder() {
        let mut ui = state();
        let (live, row, column) = ui.input(10);
        assert_eq!(live[2].text(), "", "an empty prompt is blank");
        assert_eq!((row, column), (2, 0));
        press(&mut ui, "hi");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "hi");
        press(&mut ui, "\x08\x08");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "", "erasing brings the blank prompt back");
        press(&mut ui, "hi\r");
        let (live, _, _) = ui.input(10);
        assert_eq!(live[2].text(), "", "a sent prompt is blank again");
        ui.note("a note");
        assert_eq!(texts(&ui.take()), ["a note"]);
        let (live, _, _) = ui.input(10);
        let rule = rule(&ui);
        // The bottom rule sets the status off from the input, and carries the
        // session's name.
        let bottom = texts(&live)[3].clone();
        assert!(
            bottom.ends_with("───") && bottom.starts_with('─'),
            "{bottom}"
        );
        assert_eq!(texts(&live)[..4], ["", rule.as_str(), "", bottom.as_str()]);
        assert!(texts(&live)[4].starts_with("fast"), "{}", texts(&live)[4]);
    }

    #[test]
    fn a_newline_row_has_no_indent() {
        let mut ui = state();
        ui.prompt.set("ab\ncd".into());
        let (live, row, column) = ui.input(10);
        assert_eq!(
            (live[2].text().as_str(), live[3].text().as_str()),
            ("ab", "cd")
        );
        assert_eq!((row, column), (3, 2), "the cursor is on the unindented row");
        ui.user("ab\ncd");
        assert_eq!(
            texts(&ui.take()),
            ["ab", "cd"],
            "the sent rows match the live rows"
        );
    }

    #[test]
    fn rewind_returns_the_prompt_and_keeps_the_draft() {
        let mut ui = state();
        press(&mut ui, "draft");
        ui.rewound(2, "earlier".into());
        assert_eq!(ui.prompt.text, "earlier");
        assert_eq!(
            texts(&ui.take()),
            ["rewound 2 prompts; the model no longer sees them"]
        );
        ui.key(Key::new(Code::Up));
        assert_eq!(ui.prompt.text, "draft");
    }

    #[test]
    fn replay_shows_every_message_and_fills_history() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..100 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        replay(&mut ui, &messages);
        let lines = ui.take();
        assert_eq!(lines[0].text(), "q0");
        assert_eq!(lines.last().unwrap().text(), "a99");
        assert!(!lines.iter().any(|line| line.text().contains("not shown")));
        let up = Key::new(Code::Up);
        ui.key(up);
        assert_eq!(ui.prompt.text, "q99");
        for _ in 0..100 {
            ui.key(up);
        }
        assert_eq!(ui.prompt.text, "q0");
    }

    #[test]
    fn replay_replaces_what_the_screen_showed_and_asks_for_a_repaint() {
        let mut ui = state();
        let mut messages = vec![Message::text(Role::System, "sys".into())];
        for n in 0..3 {
            messages.push(Message::text(Role::User, format!("q{n}")));
            messages.push(Message::text(Role::Assistant, format!("a{n}")));
        }
        replay(&mut ui, &messages);
        assert!(ui.take_repaint());
        assert_eq!(ui.take().last().unwrap().text(), "a2");
        // The two last prompts were dropped: their rows are not added to the
        // old transcript, and the draw is told to replace the screen.
        messages.truncate(3);
        replay(&mut ui, &messages);
        assert!(ui.take_repaint());
        let lines = ui.take();
        assert_eq!(lines.last().unwrap().text(), "a0");
        assert!(!lines.iter().any(|line| line.text().contains("q1")));
    }
    #[test]
    fn replay_shows_calls_without_a_result() {
        let mut ui = state();
        let mut reply = Message::text(Role::Assistant, String::new());
        for (id, command) in [("a", "pwd"), ("b", "ls")] {
            let arguments = format!(r#"{{"command":"{command}"}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let mut result = Message::text(Role::Tool, "exit 0".into());
        result.tool_call_id = Some("a".into());
        let messages = [Message::text(Role::User, "q".into()), reply, result];
        replay(&mut ui, &messages);
        let lines = ui.take();
        let pending = |text: &str| {
            let line = lines.iter().find(|line| line.text().starts_with(text));
            line.unwrap().text().contains("  no result")
        };
        assert!(pending("$ ls") && !pending("$ pwd"));
        assert!(lines.last().unwrap().text().starts_with("$ ls  no result"));
    }
    #[test]
    fn a_view_call_shows_its_file_or_why_it_has_none() {
        let mut ui = state();
        let mut reply = Message::text(Role::Assistant, String::new());
        for id in ["a", "b", "c"] {
            let arguments = format!(r#"{{"command":"{id}","view":true}}"#);
            reply.tool_calls.push(ToolCall::shell(id.into(), arguments));
        }
        let result = |id: &str, error: Option<&str>| {
            let result = ToolResult {
                exit_code: Some(0),
                error: error.map(Into::into),
                ..ToolResult::new(conversation::Status::Exited)
            };
            Message::tool(id.into(), result, "exit 0".into())
        };
        let mut viewed = result("a", None);
        viewed.files = vec![crate::media::Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "a".repeat(64),
            name: None,
        }];
        // The last lost its file to the user: it shows no reason.
        let messages = [
            Message::text(Role::User, "q".into()),
            reply,
            viewed,
            result("b", Some("stdout was empty")),
            result("c", None),
        ];
        replay(&mut ui, &messages);
        let lines: Vec<String> = ui.take().iter().map(Line::text).collect();
        let line = |command: &str| lines.iter().find(|l| l.starts_with(command)).unwrap();
        assert!(line("$ a").contains("image/png 1x1, 10 bytes"), "{lines:?}");
        assert!(line("$ b").contains("no file: stdout was empty"));
        assert!(!line("$ c").contains("no file"));
        // A refusal in a conversation that holds files says how to fix it.
        let refused = Error::new("HttpStatus").with(Fact::Status(400));
        finish(&mut ui, Err(refused.clone()), 0);
        let hint = "the conversation holds files: ctrl-g removes them";
        assert!(!ui.take().iter().any(|l| l.text() == hint));
        let files = refused.with(Fact::Files("/s".into()));
        finish(&mut ui, Err(files), 0);
        assert!(ui.take().iter().any(|l| l.text() == hint));
    }

    /// The input's frame is the accent: both rules, the phase in the top one,
    /// and the session's name in its own style at the bottom rule's end.
    #[test]
    fn every_input_frame_row_is_accent() {
        let mut ui = state();
        ui.width = 60;
        ui.meta.name = Some("parser".into());
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.prompt.set("typed".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let top = shown
            .iter()
            .position(|row| row.starts_with('\u{2500}'))
            .expect("the top rule");
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        // One blank row sets the block off, then the frame: rule, prompt,
        // rule, status line.
        assert_eq!((top, bottom), (1, 3), "{shown:?}");
        assert_eq!(rows[top].0, [(Style::Accent, shown[top].clone())]);
        let phase = ui.phase().expect("the turn's phase");
        assert!(shown[top].contains(&phase), "the phase is the rule's");
        // The bottom rule's badge keeps the name's own style; the cells
        // around it are the frame's.
        assert_eq!(rows[bottom].0[0].0, Style::Accent);
        assert_eq!(rows[bottom].0[1], (Style::Name, " parser ".into()));
        assert_eq!(rows[bottom].0[2].0, Style::Accent);
        // The accent stops at the frame: the status line is not part of it.
        assert_ne!(rows[bottom + 1].0[0].0, Style::Accent);
    }

    /// The words between the rules keep the foreground color, however loud
    /// the frame around them is.
    #[test]
    fn the_typed_text_keeps_the_foreground_color() {
        let mut ui = state();
        ui.width = 40;
        ui.meta.name = Some("parser".into());
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.prompt.set("two\nlines".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        for row in ["two", "lines"] {
            let at = shown
                .iter()
                .position(|text| text == row)
                .unwrap_or_else(|| panic!("no {row:?} row: {shown:?}"));
            assert_eq!(
                rows[at].0,
                [(Style::Plain, row.into())],
                "the prompt is not the frame's: {shown:?}"
            );
        }
    }

    /// Only the prompt's own rows stand between the two rules: the question,
    /// the children and the way back from a scroll are the strip above them.
    #[test]
    fn only_input_is_between_the_rules() {
        let mut ui = state();
        ui.width = 60;
        ui.height = 24;
        ui.agents = vec![("parent/review".into(), true)];
        ui.scroll = 2;
        ui.scroll_max = 2;
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        ui.update(Event::Requested);
        ui.prompt.set("two\nlines".into());
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let top = shown
            .iter()
            .position(|row| row.starts_with('\u{2500}'))
            .expect("the top rule");
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        assert_eq!(shown[top + 1..bottom], ["two", "lines"], "{shown:?}");
        assert!(
            (top + 1..bottom).all(|at| rows[at].0.iter().all(|(style, _)| *style == Style::Plain)),
            "the rows between the rules are the prompt's: {shown:?}"
        );
        // The strip sits above the top rule, the status line under the bottom.
        assert_eq!(top, 2, "{shown:?}");
        assert_eq!(shown[0], "\u{2884} working \u{b7} /session parent/review");
        assert!(
            shown[top - 1].ends_with("\u{2193} latest message \u{b7} esc"),
            "{:?}",
            shown[top - 1]
        );
        assert_eq!(bottom + 1, shown.len() - 1, "the status line is last");
        assert!(shown[bottom + 1].starts_with("fast"), "{shown:?}");
    }

    /// The picker opens under the bottom rule, and the status line stays the
    /// last row.
    #[test]
    fn the_picker_renders_under_the_bottom_rule() {
        let mut ui = state();
        ui.width = 60;
        ui.height = 24;
        press(&mut ui, "/");
        let (rows, _, _) = ui.input(24);
        let shown = texts(&rows);
        let bottom = shown
            .iter()
            .rposition(|row| row.ends_with("\u{2500}\u{2500}\u{2500}"))
            .expect("the bottom rule");
        assert!(
            shown[bottom + 1].starts_with('\u{203a}'),
            "the list opens under the rule: {shown:?}"
        );
        let last = shown.len() - 1;
        assert!(bottom + 1 < last, "the picker has rows: {shown:?}");
        assert!(shown[last].starts_with("fast"), "the status line is last");
        // The count that closes the list is the row above the status line.
        let count = &shown[last - 1];
        assert!(
            count.split_once('/').is_some_and(|(shown, all)| {
                shown.chars().all(|ch| ch.is_ascii_digit())
                    && all.chars().all(|ch| ch.is_ascii_digit())
            }),
            "the list ends with its count: {shown:?}"
        );
    }

    /// The status line names the key that stops a running turn, and gives it
    /// up before any fact.
    #[test]
    fn the_status_line_names_no_key_and_no_price_without_rates() {
        let mut ui = state();
        ui.meta.http = true;
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        begin(&mut ui);
        ui.since = Some(ui.clock.now());
        // A running turn says so in the top rule's phase; the line keeps the
        // facts and no key hint of its own.
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        assert!(!ui.status(80).text().contains("ctrl-c"));
        finish(&mut ui, Ok(Outcome::Completed), 10);
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        // A profile with no rates shows no price, in the line or at the end
        // of a turn, even when the provider reported one.
        ui.meta.cost = false;
        assert_eq!(ui.status(80).text(), "fast \u{b7} HTTP allowed");
        ui.usage.add(
            Some(Usage {
                prompt_tokens: 1000,
                completion_tokens: 100,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: None,
                cost_usd: Some(0.42),
            }),
            None,
        );
        assert_eq!(
            ui.status(80).text(),
            "fast \u{b7} 1.1k ctx \u{b7} HTTP allowed",
            "no price line without the profile's rates"
        );
        ui.meta.cost = true;
        assert_eq!(
            ui.status(80).text(),
            "fast \u{b7} 1.1k ctx \u{b7} $0.42 \u{b7} HTTP allowed"
        );
    }
}
