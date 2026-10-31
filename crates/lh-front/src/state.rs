//! The front end's state, split by whose it is: `Core` is the session as a
//! value, which a terminal and a page hold the same, and `Local` is the screen
//! this view reads it on and how far back it has scrolled.

use crate::{
    grid,
    input::{Input, Mouse},
    line::{
        CallStatus, Line, Row, RowKind, Spacing, Style, Tool as CallTool, clip, layout, plural,
        safe, tokens,
    },
    markdown::Blocks,
    pick::{Kind, Pick},
    prompt::{INPUT_LIMIT, Prompt, clean},
    scene::{Block, Cursor, Fill, HitKind, Scene, Size, Span},
    width::columns,
};
use lh_core::{
    authority::Question,
    command::{Command, Confirm, usages},
    conversation::{self, Message, Role, Tool},
    error::{Error, Fact, Result},
    event::Event,
    keys::{Bindings, Bound, Code, Key},
    live::Level,
    meta::Meta,
    policy::Approval,
    record::{Outcome, Record},
    time::Moment,
    usage::{Rate, UsageTotal},
    warming,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

/// How long after a question appears an answer counts, in milliseconds: typing
/// that was meant for the prompt cannot answer it.
pub const GUARD: u64 = 400;
/// Shown where a compaction prompt went; the summary follows.
pub const COMPACTING: &str = "compaction: the reply is the summary";
/// Shown where a resume prompt went, after a compaction cut a turn.
pub const RESUMING: &str = "resumed after the compaction";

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
pub fn rate(rate: Rate) -> Option<String> {
    let speed = rate.per_second()?;
    let about = if rate.measured { "~" } else { "" };
    Some(match speed {
        ..10.0 => format!("{about}{speed:.1}/s"),
        _ => format!("{about}{}/s", tokens(speed.round() as u64)),
    })
}

/// The `/cache` diagnostic shared by both hosts. Refresh accounting never
/// substitutes for the last inference request's context or throughput.
pub fn cache_diagnostic(
    status: &warming::Status,
    usage: &UsageTotal,
    requests: usize,
    now_ms: u64,
) -> String {
    format!(
        "{}\nwarming requests: {requests} · {} input · {} output · cost {}",
        status.text(now_ms),
        tokens(usage.prompt),
        tokens(usage.completion),
        usage.cost().unwrap_or_else(|| "unknown".into()),
    )
}

/// The bytes a native window keeps before its oldest rows leave. A page sets
/// its own through `Env`.
pub const WINDOW_BYTES: usize = 16 * 1024 * 1024;
/// The finished call rows a click can open the output of, kept most recent
/// last: a session's whole history needs no row here, the transcript shows
/// only what the view holds.
const OUTPUTS: usize = 512;
/// The approval strip's own key for the whole call it could not show.
const SHOW_CALL: &str = "v shows the whole call";
/// The rows one block of calls keeps before it folds on its own: a turn's
/// calls are a few hundred rows at most, and the block is held twice, once in
/// the transcript and once for the row it folds into.
const BLOCK: usize = 256;
/// The narrowest a `/help` description gets beside the name it belongs to.
const HELP_DESCRIPTION: usize = 20;
/// The widest the names of `/help` take, so what they do keeps the room.
const HELP_NAME: usize = 26;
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
pub const LOGO: [&str; 3] = ["    ▄█    ▄█", "  ▄███  ▄███", "▄█████▄█████"];
/// The cells the logo takes, and the space between it and the facts.
pub const LOGO_WIDTH: usize = 12;
pub const LOGO_GAP: usize = 2;
/// The cells the banner keeps clear at each side of the screen.
pub const BANNER_SIDE: usize = 2;
/// What a screen needs before the big banner leaves the conversation room:
/// its three rows, the blank rows over and under them, the input's rows, and
/// some of the conversation.
pub const BANNER_MIN_HEIGHT: usize = 13;

/// What the program calls itself, as the banner shows it: the name with the
/// glyphs that stand for the logo, the title alone, and the version. The host
/// fills them from the crate's own constants, so the text is written once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Program {
    pub name: &'static str,
    pub title: &'static str,
    pub version: &'static str,
}

/// An authority target with escaped display text, layout and input guard.
/// `live` keeps it above the prompt; otherwise the transcript carries it.
/// Closing the display neither answers nor cancels accepted work.
#[derive(Clone, Debug)]
pub struct Ask {
    pub question: Question,
    pub live: bool,
    /// When an answer counts: a mark of the session's clock.
    pub ready: Moment,
}

/// The spinner's frames for work that is not an agent (cli-spinners
/// `dots10`). Each one stands for `SPIN` of a turn's time.
pub const FRAMES: [char; 7] = ['⢄', '⢂', '⢁', '⡁', '⡈', '⡐', '⡠'];
/// The spinner's frames for a child agent (cli-spinners `dots`): a second
/// set, so a row that waits on an agent never reads as a call that runs.
pub const AGENT_FRAMES: [char; 8] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧'];
/// How long one spinner frame stands for.
pub const SPIN: Duration = Duration::from_millis(80);

/// The spinner's frame once a turn has run `elapsed`.
pub fn frame(elapsed: Duration) -> char {
    let step = elapsed.as_millis() / SPIN.as_millis();
    FRAMES[step as usize % FRAMES.len()]
}

/// The spinner's frame for a child agent that has run `elapsed`.
pub fn agent_frame(elapsed: Duration) -> char {
    let step = elapsed.as_millis() / SPIN.as_millis();
    AGENT_FRAMES[step as usize % AGENT_FRAMES.len()]
}

/// `12s`, or `12.3s` with `tenths`; `1m15s` from a minute; `1h02m05s` from an
/// hour. Cut, not rounded, so a running clock never shows `60.0s`.
pub fn duration(elapsed: Duration, tenths: bool) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 if tenths => format!("{secs}.{}s", elapsed.subsec_millis() / 100),
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m{:02}s", secs / 3600, secs / 60 % 60, secs % 60),
    }
}

/// A count as a rule says it: `↑ 3 more`, or `↑ 3` when the row is tight.
pub fn count_label(glyph: char, count: usize, more: bool) -> String {
    match more {
        true => format!(" {glyph} {count} more "),
        false => format!(" {glyph} {count} "),
    }
}

/// A queued prompt waiting for the turn's next pause: the `»` of the input's
/// frame in the accent, its place in the queue when several wait, and its own
/// first line as the prompt's. It keeps its whole first line: the grid is
/// what makes it fit.
fn waiting(ordinal: Option<usize>, text: &str) -> Line {
    let mut first = text.lines().next().unwrap_or("").to_owned();
    if text.contains('\n') {
        first.push_str(" \u{2026}");
    }
    let mut line = Line::raw(Style::Accent, "\u{bb} ".into());
    if let Some(number) = ordinal {
        line = line.and(Style::Secondary, format!("{number}. "));
    }
    line.and(Style::Plain, safe(&first))
}

/// The column span `needle` takes in `row`, when the row shows it.
pub fn span(row: &Line, needle: &str) -> Option<(usize, usize)> {
    let text = row.text();
    let at = text.find(needle)?;
    let start = crate::width::columns(&text[..at]);
    Some((start, start + crate::width::columns(needle)))
}

/// The keys a waiting question offers, and what clicking each does: each
/// names the question `id` it was drawn for, when it is an approval.
pub fn answers(row: &Line, id: Option<u64>) -> Vec<Hit> {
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
                click: Click::Answer(yes, id),
            });
        }
    }
    hits
}

/// The session as any view shows it: the transcript it prints, the turn it
/// runs, what that turn spent, and what its status line says. No path, no
/// clock and no terminal is in it.
#[derive(Default)]
pub struct Core {
    /// The session's portable facts, as its banner shows them.
    pub meta: Meta,
    /// The text typed, its cursor, and the prompts sent before.
    pub prompt: Prompt,
    /// The last failure's name, as the status line shows it.
    pub message: String,
    /// Set while a turn runs.
    pub activity: Option<&'static str>,
    /// What the model's own events say it is doing, when they say anything.
    pub model_activity: Option<ModelActivity>,
    /// When the running turn started, on the session's clock.
    pub since: Option<Moment>,
    /// A turn another view of the session started and did not end: it shows
    /// as running here until a `Done`, or `busy`, says it is not.
    pub following: bool,
    /// What each key does, from config.
    pub keys: Bindings,
    /// The names a config gives the `/` commands.
    pub aliases: lh_core::command::Aliases,
    pub usage: UsageTotal,
    /// Cache refreshes are billed separately from inference context and speed.
    pub warming_usage: UsageTotal,
    pub warm_requests: usize,
    /// The authority's current refresh policy decision.
    pub warming: warming::Status,
    /// The session's log is faulted: the status line says
    /// `log failed · reopen` until a run reopens it.
    pub log_failed: bool,
    /// What the session's children spent, and theirs, as last read.
    pub children: UsageTotal,
    /// Live/idle descendants of the selected session, not historical parents.
    pub agents: Vec<Child>,
    /// What the running or last turn used.
    pub turn: UsageTotal,
    /// Prompts sent while the turn runs, waiting for its next pause.
    pub pending: Vec<String>,
    /// The block of calls since the last row the user can read, while it is
    /// open: what a row arriving now folds into one row.
    group: Option<Group>,
    /// The blocks the reader opened, by the key of the call they began with.
    opened: BTreeSet<String>,
    /// The blocks that folded, by their key.
    groups: BTreeMap<String, Group>,
    /// The block each header row folds or opens, by the header's row id: a
    /// click on the row turns it over. A row is never found by its text.
    folds: BTreeMap<u64, String>,
    /// The transcript this view keeps, oldest first, with no width in it.
    pub body: Vec<Row>,
    /// The bytes `body` holds, so trimming it is not a scan.
    pub body_bytes: usize,
    /// How many rows at the front of `body` came from before the window. They
    /// are drawn, and they are not the window: a page never sees one.
    pub head: usize,
    /// The id the next appended row takes.
    next_row: u64,
    /// The smallest id the window holds: a page drops every row below it.
    pub window_first: u64,
    /// The log offset the oldest row kept began at.
    first_start: u64,
    /// The id a read-back row takes next, counting down from the top: below
    /// every id the window appends, so a page never sees one.
    read_back: u64,
    /// How many rows the window budget has dropped.
    pub dropped: u64,
    /// Nothing older is left to read back.
    pub exhausted: bool,
    /// What `body_bytes` may reach before the oldest rows leave; zero is the
    /// native default, and a page sets its own.
    pub window: usize,
    /// The window's generation: a page rebuilds when it changes.
    pub generation: u64,
    /// The body's layout generation: it moves whenever rows leave the front
    /// of the window, so a view's wrap cache knows to start again.
    pub body_gen: u64,
    /// The live block's generation: it is re-sent when it changes.
    pub live_gen: u64,
    /// The body index of the newest user message's first row: the one the
    /// top of the transcript pins.
    pub user_row: Option<usize>,
    /// Rows went to the transcript; the next turn is set apart from them.
    pub printed: bool,
    /// The spacing of the last row, kept as rows print, so a call block and
    /// the reply text around it never touch.
    pub last: Option<Spacing>,
    /// The reply text streamed since its message record began, as sent. The
    /// record completes it when the stream lost its end: a line that never
    /// landed, a reader that joined as the turn closed.
    pub streamed_text: String,
    /// The streamed block has text, and a blank line waits for more.
    pub begun: bool,
    pub blank: bool,
    pub stream_style: Style,
    /// The Markdown blocks the streamed text left open.
    pub blocks: Blocks,
    pub streamed: bool,
    /// Stored messages are being shown again; the whole trace goes out once.
    pub replaying: bool,
    /// The calls the turn made that have no result yet, as asked for.
    pub calls: Vec<Call>,
    /// The calls waiting for an answer, the session's own and its children's,
    /// in the order they came; the first is shown.
    pub asking: VecDeque<Ask>,
    /// A compaction runs inside the turn.
    pub compacting: bool,
    /// Replies whose thinking the last request left out.
    pub unsent: usize,
    /// Bytes for the terminal itself, written before the next frame.
    pub notification: String,
    /// The unfinished row of streamed text, which the terminal wraps itself.
    pub stream: String,
}

/// Only observed model requests show a phase; a busy turn alone does not. A
/// call the request made names it `tooling`, or `agenting` while one of them
/// waits on a child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelActivity {
    Requested,
    Generating,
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

/// What a front end must do after a key. A word that names a snippet stays a
/// word: where the file is, and whether it runs, is the host's to resolve.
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
    /// Show this text in the pager: the whole call a question waits on,
    /// when the strip had no room for all of it.
    Page(String),
    /// Show the transcript again: a block of calls the reader folded or
    /// opened no longer reads the way the log alone would.
    Relay,
    /// Replace the `$` word from this start to the cursor with the snippet
    /// that word names, in at most this many bytes; `runs` when an executable
    /// one gives what it prints.
    Snippet(usize, String, usize, bool),
    /// Answer only the displayed authority question; stale answers never retry.
    Answer {
        run: u64,
        id: u64,
        choice: Approval,
    },
    Cancel,
    /// Show the session before this one, or after it, among those that run
    /// or finished unseen: the host names the list.
    Step(bool),
    Quit,
}

/// What a click on a row of the frame does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Click {
    /// The row that says a scroll is in effect: back to the newest row.
    Latest,
    /// The session's name in the bottom rule: the list of sessions.
    Session,
    /// A running child's row: that child's session.
    Child(String),
    /// A hint of the question that waits: answered as that key would, and
    /// only while the approval it was drawn for, when it names one, waits.
    Answer(bool, Option<u64>),
    /// A count of the rows the prompt hides: the cursor to the prompt's
    /// start or its end.
    Jump(bool),
    /// The turn's phase in the top rule: cancel the turn.
    Cancel,
    /// A row of the open list: choose it, and twice, take it.
    Pick(usize),
}

/// One clickable span of a frame row: from `start`, before `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub click: Click,
}

/// The rows pinned under the transcript, the cursor's place among them, and
/// what a click on each row does.
pub struct Pinned {
    pub rows: Vec<Line>,
    pub row: usize,
    pub column: usize,
    /// One entry per row of `rows`, in the same order.
    pub hits: Vec<Vec<Hit>>,
}
impl Pinned {
    /// What a click at `column` of `row`, counted from the screen's top, does:
    /// `None` over a row that asks for nothing. `height` is the screen the
    /// rows are pinned to the bottom of.
    pub fn hit(&self, column: usize, row: usize, height: usize) -> Option<Click> {
        let top = height.saturating_sub(self.rows.len());
        let spans = self.hits.get(row.checked_sub(top)?)?;
        (spans.iter())
            .find(|hit| hit.start <= column && column < hit.end)
            .map(|hit| hit.click.clone())
    }
}

/// One token of the status line: the words, how they are styled, what a click
/// on them does, and how soon a narrow line gives them up.
pub struct Token {
    pub text: String,
    pub style: Style,
    pub action: Option<&'static str>,
    pub rank: u8,
}

/// A whole frame after the transcript body has been wrapped: the rows, what
/// each belongs to, the clickable spans, the cursor, and the viewport facts a
/// backfill needs. `Scene` is its portable form; this type keeps the hit
/// values the input path acts on.
pub struct Frame {
    pub size: Size,
    pub rows: Vec<Line>,
    blocks: Vec<Block>,
    hits: Vec<Vec<Hit>>,
    pub cursor: Option<(usize, usize)>,
    /// The first screen row of the transcript this frame drew, counted from
    /// the banner's first, and how many rows the viewport holds under the
    /// pinned row.
    pub shown: (usize, usize),
    pub wants: bool,
}
impl Frame {
    /// The portable frame both renderers consume. Strings are owned here, so
    /// the scene outlives the wrapped rows it was assembled from.
    pub fn scene(&self) -> Scene<'static> {
        let rows = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let spans: Vec<Span<'static>> = (line.0.iter())
                    .map(|(style, text)| Span {
                        style: core_style(*style),
                        text: text.clone().into(),
                    })
                    .collect();
                let fill = if spans
                    .iter()
                    .any(|span| span.style == crate::scene::Style::User)
                {
                    Fill::User
                } else {
                    Fill::None
                };
                let hits = self
                    .hits
                    .get(index)
                    .into_iter()
                    .flatten()
                    .map(|hit| crate::scene::Hit {
                        kind: core_hit(&hit.click),
                        start: hit.start as u32,
                        end: hit.end as u32,
                        value: match &hit.click {
                            Click::Pick(index) => index.to_string().into(),
                            Click::Child(id) => id.clone().into(),
                            Click::Answer(_, Some(id)) => id.to_string().into(),
                            _ => "".into(),
                        },
                    })
                    .collect();
                crate::scene::Row {
                    key: index as u32 + 1,
                    block: self.blocks[index],
                    fill,
                    flags: 0,
                    spans,
                    hits,
                }
            })
            .collect();
        Scene {
            size: self.size,
            rows,
            cursor: self.cursor.map(|(row, column)| Cursor {
                row: row as u16,
                column: column as u16,
            }),
        }
    }
}
fn core_style(style: Style) -> crate::scene::Style {
    match style {
        Style::Plain => crate::scene::Style::Plain,
        Style::User => crate::scene::Style::User,
        Style::Secondary => crate::scene::Style::Secondary,
        Style::Accent => crate::scene::Style::Accent,
        Style::Name => crate::scene::Style::Name,
        Style::Bold => crate::scene::Style::Bold,
        Style::Italic => crate::scene::Style::Italic,
        Style::BoldItalic => crate::scene::Style::BoldItalic,
        Style::Link => crate::scene::Style::Link,
        Style::Code => crate::scene::Style::Code,
        Style::Badge => crate::scene::Style::Badge,
    }
}
fn core_hit(click: &Click) -> HitKind {
    match click {
        Click::Latest => HitKind::Latest,
        Click::Session => HitKind::Session,
        Click::Child(_) => HitKind::Child,
        Click::Answer(true, _) => HitKind::AnswerYes,
        Click::Answer(false, _) => HitKind::AnswerNo,
        Click::Jump(true) => HitKind::JumpStart,
        Click::Jump(false) => HitKind::JumpEnd,
        Click::Cancel => HitKind::Cancel,
        Click::Pick(_) => HitKind::Pick,
    }
}
/// The row a frame pins to the top of the transcript, when the newest user
/// message's first row is above what the viewport shows.
pub fn sticky_at(
    user_screen: Option<usize>,
    total: usize,
    viewport: usize,
    scroll: usize,
) -> Option<usize> {
    let index = user_screen?;
    let from = total.saturating_sub(viewport + scroll);
    (viewport > 1 && index < from).then_some(index)
}

/// A tool call waiting for its result, since it was asked for. The output
/// itself stays in a file the host names: only its name is here.
#[derive(Clone, Debug)]
pub struct Call {
    pub id: String,
    /// The model's one sentence, shown in place of the command when
    /// descriptions are on; empty when the model gave none.
    pub description: String,
    pub command: String,
    /// The saved output it reads as stdin, and the name its own gets.
    pub input: Option<String>,
    pub output: Option<String>,
    /// Stdout is a file for the model.
    pub view: bool,
    /// The tool: `shell`; `mcp`, whose `command` is its server, tool, and
    /// arguments; or `agent`, whose `command` is the call in a line.
    pub tool: &'static str,
    /// When it was asked for, on the session's clock.
    pub since: Moment,
    /// The policy rule that asked or denied, as the record says it.
    pub why: Option<String>,
}

/// One child agent of the session, as the strip above the prompt shows it:
/// its name, the word for what it is doing, and when its turn began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    /// The child's session id, as `/session` names it.
    pub id: String,
    /// Its name within the session, its id's last part.
    pub name: String,
    pub busy: bool,
    /// What it is doing now, in the phases a turn's rule names.
    pub activity: Option<&'static str>,
    /// When the turn it runs began, on the session's clock.
    pub since: Option<Moment>,
}

/// The calls and the thinking between them printed since the last row the
/// user can read: they fold into one row when one arrives, a row a click
/// opens again.
#[derive(Clone, Default)]
struct Group {
    /// The first call's id: with the count and the label, what the row the
    /// block folds into is keyed by.
    first: String,
    /// The calls, not the thinking rows: a block without one has nothing to
    /// fold.
    calls: usize,
    /// The rows the block printed, as they were printed.
    rows: Vec<Row>,
    /// The first body index the block occupies.
    start: usize,
    /// What the calls took, as their results timed them.
    elapsed: Duration,
    /// The last thing the block ran: the model's description or the command.
    label: String,
    /// A call failed, an exit code or an edit the user cannot see folded away.
    attention: bool,
}

/// What a block of calls is keyed by: its first call, its count and the last
/// thing it ran, so two blocks are one only when they read the same.
fn group_key(group: &Group) -> String {
    format!("{}:{}:{}", group.first, group.calls, group.label)
}

/// What a replay reads of a session: the messages it offers as history, the
/// newest records, and the counts it resumes with. The log itself stays with
/// the host.
pub struct Replay<'a> {
    pub messages: &'a [Message],
    pub tail: &'a [Record],
    pub skipped: usize,
    pub usage: &'a UsageTotal,
    pub warming: &'a UsageTotal,
    pub warm_requests: usize,
    pub open: bool,
}

impl Core {
    /// The bell and notification to write before the next frame, once.
    pub fn take_notification(&mut self) -> String {
        std::mem::take(&mut self.notification)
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
    /// The prompt as an editor left it, with the one newline an editor adds
    /// dropped.
    pub fn edited(&mut self, text: String) {
        let text = clean(&text);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        self.prompt.set(text.into());
    }
    /// The command palette: every command over what is typed, spliced in
    /// where the cursor is and never sent. An empty draft takes the `/` the
    /// command list opens with; a draft in hand is not given one mid-word.
    pub fn palette(&mut self, local: &mut Local) {
        if self.prompt.text.is_empty() {
            self.prompt.set("/".into());
            let items = crate::pick::commands(&self.aliases);
            local.pick = Some(Pick::new(Kind::Command, "/", items, ""));
            return;
        }
        let at = self.prompt.cursor.min(self.prompt.text.len());
        let head = self.prompt.text[..at].to_owned();
        let items = (crate::pick::commands(&self.aliases).into_iter())
            .map(|item| crate::pick::Item {
                value: format!("/{}", item.value),
                ..item
            })
            .collect();
        local.pick = Some(Pick::new(Kind::Palette, &head, items, ""));
    }
    /// The word the open list filters by, or `None` once the prompt left it:
    /// the text before it changed, the cursor went before it, or it holds
    /// what its kind cannot.
    pub fn word<'a>(&'a self, local: &Local) -> Option<&'a str> {
        let pick = local.pick.as_ref()?;
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        if !text.starts_with(&pick.head) || cursor < pick.start {
            return None;
        }
        let word = text.get(pick.start..cursor)?;
        let spaces = pick.kind == Kind::Argument;
        let bad = |ch: char| ch == '\n' || (!spaces && ch.is_whitespace());
        (!word.contains(bad)).then_some(word)
    }
    /// Filter the open list by the prompt's word, or close it: a list whose
    /// word is gone, or a command list nothing matches.
    pub fn refilter(&self, local: &mut Local) {
        let word = self.word(local).map(str::to_owned);
        match (word, local.pick.as_mut()) {
            (Some(word), Some(pick)) => pick.filter(&word),
            _ => local.pick = None,
        }
        if (local.pick.as_ref()).is_some_and(|pick| {
            matches!(pick.kind, Kind::Command | Kind::Palette) && pick.matches().is_empty()
        }) {
            local.pick = None;
        }
    }
    /// Close the open list. The palette takes the letters that filtered it
    /// along: they were typed to find a command, never for the draft.
    pub fn close_pick(&mut self, local: &mut Local) {
        let typed = self.word(local).map(str::len);
        let Some(pick) = local.pick.take() else {
            return;
        };
        if let (Kind::Palette, Some(typed)) = (pick.kind, typed) {
            // Erasing never grows the prompt, so it cannot fail its limit.
            let _ = self.prompt.splice(pick.start, pick.start + typed, "");
        }
    }
    /// A `/` command, or an alias of one, that takes an argument gets its
    /// space.
    pub fn space(&mut self, name: &str) {
        let name = name.strip_prefix('/').unwrap_or(name);
        let Some(command) = self.aliases.canonical(name) else {
            return;
        };
        if usages().any(|(known, arg)| known == command && arg.is_some()) {
            let _ = self.prompt.insert(" ");
        }
    }
    /// The list a `/` line opens while its name is typed: the commands and
    /// the aliases that match it. A space, a line break, or no match leaves it
    /// closed.
    pub fn commands(&mut self, local: &mut Local) {
        if local.pick.is_some() {
            return;
        }
        let (text, cursor) = (&self.prompt.text, self.prompt.cursor);
        let word = (text.strip_prefix('/'))
            .filter(|_| !text.contains('\n'))
            .and_then(|_| text.get(1..cursor));
        let Some(word) = word.filter(|word| !word.contains(char::is_whitespace)) else {
            return;
        };
        let items = crate::pick::commands(&self.aliases);
        let pick = Pick::new(Kind::Command, "/", items, word);
        if !pick.matches().is_empty() {
            local.pick = Some(pick);
        }
    }
    /// Tab on a `/` line whose name stands alone: one match completes it,
    /// several open the list. `Some` when the line already names a command
    /// whose argument may have choices the host holds.
    pub fn complete(&mut self, local: &mut Local) -> Option<(&'static str, String)> {
        let line = self.prompt.text.clone();
        let text = line.strip_prefix('/')?.trim_start();
        let name = text.split_whitespace().next().unwrap_or("");
        if text.len() > name.len() {
            let rest = text[name.len()..].trim_start().to_owned();
            return self.aliases.canonical(name).map(|command| (command, rest));
        }
        // A name typed whole completes to itself, even when it starts
        // another: `/s` is the alias, never the start of `/session`.
        let names = lh_core::command::names(&self.aliases);
        let exact: Vec<(String, bool)> = (names.iter())
            .filter(|(known, _)| known == name)
            .cloned()
            .collect();
        let found: Vec<(String, bool)> = match exact.len() {
            0 => (names.into_iter())
                .filter(|(known, _)| known.starts_with(name))
                .collect(),
            _ => exact,
        };
        match &found[..] {
            [] => {}
            [(one, takes)] => {
                let space = if *takes { " " } else { "" };
                self.prompt.set(format!("/{one}{space}"));
            }
            _ => {
                let start = line.len() - text.len();
                let items = crate::pick::commands(&self.aliases);
                local.pick = Some(Pick::new(Kind::Command, &line[..start], items, name));
            }
        }
        None
    }
    /// One logical line: prefix, tool label, description (or command), and
    /// metadata. Scrollback wrapping belongs to the terminal, not the log.
    pub fn call(&self, call: &Call, note: Option<Line>, prefix: &str) -> Line {
        let mut text = match call.tool {
            "shell" => String::new(),
            tool => format!("{tool} "),
        };
        if self.meta.described && !call.description.is_empty() {
            text.push_str(&call.description);
        } else {
            // A literal command shows its first line, with an ellipsis for more.
            text.push_str(call.command.lines().next().unwrap_or(""));
            if call.command.contains('\n') {
                text.push_str(" …");
            }
        }
        let mut line = Line::raw(Style::Secondary, format!("{prefix}{}", safe(&text)));
        if let Some(note) = note {
            line.0.extend(note.0);
        }
        line
    }
    /// Local cancellation must hide the request before its final events arrive.
    pub fn model_stopped(&mut self) {
        self.model_activity = None;
    }
    /// No turn of another view runs here any more: the `Started` this view
    /// saw left no `Done`, and `busy` says nothing holds the log.
    pub fn unfollowed(&mut self) {
        if !self.following {
            return;
        }
        self.following = false;
        self.activity = None;
        self.model_stopped();
        self.since = None;
    }
    /// Whether a call waits for an answer.
    pub fn asking(&self) -> bool {
        !self.asking.is_empty()
    }
    /// The questions are gone once the turn stops; the calls' results show
    /// what happened. This clears presentation only, never execution permission.
    pub fn answered(&mut self) {
        self.asking.clear();
    }
    /// `? command`, the call's description when the user reads them, its
    /// details, and the rule that asks, each wrapped to `width` and kept off
    /// the left edge, so a long call reads as a block.
    pub fn request(&self, ask: &Ask, width: usize) -> Vec<Line> {
        let (command, _, _) = layout(&ask.question.call, "? ", "  ", width, 0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        // What the call is for, before the facts every call shares: a call
        // with no description, or one the user does not read, adds no row.
        let intent = if self.meta.described && !ask.question.description.is_empty() {
            layout(&ask.question.description, "  ", "  ", width, 0).0
        } else {
            Vec::new()
        };
        rows.extend(
            [
                intent,
                layout(&ask.question.details, "  ", "  ", width, 0).0,
                layout(&ask.question.why, "  ", "  ", width, 0).0,
            ]
            .concat()
            .into_iter()
            .map(|text| Line::raw(Style::Secondary, text)),
        );
        rows
    }
    /// The rows of the question that waits: the view's own confirmation when
    /// one is open, else the call waiting for an answer.
    pub fn question_rows(&self, width: usize, confirm: Option<&Confirm>) -> Vec<Line> {
        if let Some(confirm) = confirm {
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
        let mut rows = Vec::new();
        if ask.live {
            rows.extend(self.request(ask, width));
        }
        let keys = ["y runs it once", "n declines", "esc cancels the turn"];
        rows.push(Line::parts(keys.map(|key| (Style::Accent, key.into()))).clip(width));
        rows
    }
    /// The question's own rows, with no width in them: the call and its
    /// details, which a page sets above its buttons and a terminal wraps.
    pub fn approval_lines(&self) -> Vec<Line> {
        let Some(ask) = self.asking.front() else {
            return Vec::new();
        };
        let mut rows =
            vec![Line::raw(Style::Accent, "? ".into()).and(Style::Plain, safe(&ask.question.call))];
        if self.meta.described && !ask.question.description.is_empty() {
            rows.push(Line::raw(Style::Secondary, safe(&ask.question.description)));
        }
        if !ask.question.details.is_empty() {
            rows.push(Line::raw(Style::Secondary, safe(&ask.question.details)));
        }
        if !ask.question.why.is_empty() {
            rows.push(Line::raw(Style::Secondary, safe(&ask.question.why)));
        }
        rows
    }
    /// What the model's own events say the turn is doing, as one word: the
    /// page shows it beside the clock.
    pub fn phase_word(&self) -> Option<&'static str> {
        if self.compacting {
            return Some("compacting");
        }
        if self.calls.iter().any(|call| call.tool == "agent") {
            return Some("agenting");
        }
        if !self.calls.is_empty() {
            return Some("tooling");
        }
        match self.model_activity {
            Some(ModelActivity::Requested) => Some("requested"),
            Some(ModelActivity::Generating) => Some("generating"),
            None if self.following || self.since.is_some() => Some("working"),
            None => None,
        }
    }
    /// The question rows cut to `room`, keeping the call's first row and the
    /// answer keys on the last row whatever the call needs. A cut is never
    /// silent: the row above the keys counts what it hides and names the key
    /// that shows the whole call, and a strip with no row to spare ends the
    /// row it keeps with it.
    pub fn approval(&self, width: usize, room: usize, confirm: Option<&Confirm>) -> Vec<Line> {
        let mut rows = self.question_rows(width, confirm);
        if rows.len() <= room.max(1) {
            return rows;
        }
        let mut keys = rows.pop().unwrap();
        let kept = room.saturating_sub(2).max(1);
        let hidden = rows.len() + usize::from(room < 2) - kept;
        rows.truncate(kept);
        let more = format!("\u{2026} {} \u{b7} ", plural(hidden, "more row"));
        let marker = Line::raw(Style::Secondary, more).and(Style::Accent, SHOW_CALL.into());
        let beside = |line: Line| {
            let cols = width.saturating_sub(columns(&marker.text()) + 2);
            let mut line = line.clip(cols);
            line.0.push((Style::Secondary, "  ".into()));
            line.0.extend(marker.0.iter().cloned());
            line.clip(width)
        };
        match room {
            0 | 1 => {
                keys = beside(keys);
                rows.clear();
            }
            2 => {
                let first = rows.pop().unwrap();
                rows.push(beside(first));
            }
            _ => rows.push(marker.clip(width)),
        }
        rows.push(keys);
        rows
    }
    /// The whole call a question waits on, as the pager shows it.
    pub fn approval_text(&self) -> String {
        let lines: Vec<String> = self.approval_lines().iter().map(Line::text).collect();
        lines.join("\n")
    }
    /// What `input`, read at `now`, does to the call waiting: y or n answer
    /// it, Esc and Ctrl-C cancel the turn, Ctrl-D quits. Any other input,
    /// pasted text included, restarts the guard. `open` says whether this view
    /// has a list or a question of its own open; an approval is not answered
    /// while one is.
    pub fn answer(&mut self, input: &Input, now: Moment, open: bool) -> Action {
        // Empty send cancels this approval along with the run; it never
        // answers yes or skips the approval gate for the next request.
        if let Input::Key(key) = input
            && !self.asking.is_empty()
            && !open
            && self.prompt.text.trim().is_empty()
            && !self.pending.is_empty()
            && self
                .keys
                .chain(*key)
                .iter()
                .any(|entry| !entry.twice && entry.bound == Bound::PromptSend)
        {
            return Action::SendNow;
        }
        let Some(ask) = self.asking.front_mut() else {
            return Action::None;
        };
        let mut choice = None;
        if let Input::Key(key) = input {
            let control = key.control;
            // A picker open over the question owns the keys: esc closes it,
            // and a letter filters it, so neither answers the call.
            let ready = !control && !key.alt && !open && now >= ask.ready;
            match key.code {
                Code::Char('d') if control && !open => return Action::Quit,
                Code::Char('c') if control && !open => return Action::Cancel,
                Code::Esc if !open => return Action::Cancel,
                // The whole call, however tall: it answers nothing, and the
                // guard starts again for the keys that do.
                Code::Char('v') if !control && !key.alt && !open => {
                    ask.ready = now.after(GUARD);
                    return Action::Page(self.approval_text());
                }
                Code::Char('y') if ready => choice = Some(Approval::AllowOnce),
                Code::Char('n') if ready => choice = Some(Approval::Deny),
                _ => {}
            }
        }
        let Some(choice) = choice else {
            ask.ready = now.after(GUARD);
            return Action::None;
        };
        let question = self.asking.pop_front().unwrap().question;
        Action::Answer {
            run: question.run,
            id: question.id,
            choice,
        }
    }
    /// The activity while a turn makes progress.
    pub fn working(&self) -> &'static str {
        if self.compacting {
            "compacting"
        } else {
            "working"
        }
    }
    /// Start a transcript again: no old rows, no spacing carried from the
    /// turn they showed. The window's generation moves, so a page rebuilds
    /// what it holds.
    pub fn reset_transcript(&mut self) {
        self.body.clear();
        self.body_bytes = 0;
        self.head = 0;
        self.window_first = self.next_row;
        self.dropped = 0;
        self.user_row = None;
        self.printed = false;
        self.last = None;
        self.stream.clear();
        self.streamed_text.clear();
        self.stream_style = Style::Plain;
        self.blocks = Blocks::default();
        self.begun = false;
        self.blank = false;
        self.streamed = false;
        self.group = None;
        self.opened.clear();
        self.groups.clear();
        self.folds.clear();
        self.generation = self.generation.wrapping_add(1);
        self.body_gen = self.body_gen.wrapping_add(1);
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// The rows of the window: all of `body` but the head read back from
    /// before it. A page reads only these.
    pub fn window(&self) -> &[Row] {
        &self.body[self.head..]
    }
    /// What `body_bytes` may reach before the oldest rows leave: the page's
    /// own window, or the native one.
    pub fn budget(&self) -> usize {
        match self.window {
            0 => WINDOW_BYTES,
            bytes => bytes,
        }
    }
    /// Read back `rows` from before the window, one blank row joining them to
    /// what is here. A read-back row takes an id counting down from the top,
    /// past every id the window appends, and joins the head `head` counts: it
    /// is drawn, and it is never part of the window a page reads.
    pub fn prepend(&mut self, mut rows: Vec<Row>, start: u64) {
        if rows.is_empty() {
            self.retract(start);
            return;
        }
        // When the row after the chunk is blank already, the chunk's last
        // blank row goes, so two chunks meet with one blank row, as one fold
        // would make them.
        if rows.last().is_some_and(|row| row.line.text().is_empty())
            && self
                .body
                .first()
                .is_some_and(|row| row.line.text().is_empty())
        {
            rows.pop();
        }
        let count = rows.len();
        let mut joined = Vec::with_capacity(count + self.body.len());
        for mut row in rows {
            if self.read_back == 0 {
                self.read_back = u64::MAX;
            }
            row.id = self.read_back;
            self.read_back -= 1;
            row.space = Spacing::Text;
            self.body_bytes += row.bytes();
            joined.push(row);
        }
        joined.append(&mut self.body);
        self.body = joined;
        self.head += count;
        self.body_gen = self.body_gen.wrapping_add(1);
        self.first_start = start;
        self.user_row = self.user_row.map(|index| index + count);
    }
    /// The oldest row kept began at `at`: a read back that added no row has
    /// covered it, so the next one continues before it.
    pub fn retract(&mut self, at: u64) {
        if !self.body.is_empty() {
            self.first_start = at;
        }
    }
    /// The log offset the oldest row kept began at.
    pub fn start(&self) -> u64 {
        self.first_start
    }
    /// The log holds nothing older than the oldest row kept.
    pub fn done(&mut self) {
        self.exhausted = true;
    }
    /// The transcript's unfinished rows, after the body: the reply still
    /// streaming, the calls still running, and the prompts the turn has not
    /// read. They take the place the finished rows will, so nothing moves
    /// when one lands. No width is known here; the grid wraps them.
    pub fn tail(&self, now: Moment) -> Vec<Row> {
        let mut rows = Vec::new();
        // The last row the parser read stays pending only until the next row
        // says whether it was a heading's, so it is drawn as the live row it
        // is, in the place it will keep.
        if let Some(row) = self.blocks.pending() {
            rows.push(row.clone());
        }
        if !self.stream.is_empty() {
            // The blank line the text's own rows will carry once printed.
            if self.blank {
                rows.push(Row::new(0, RowKind::Paragraph, Line(Vec::new())));
            }
            rows.push(Row::new(
                0,
                RowKind::Paragraph,
                Line::raw(self.stream_style, self.stream.clone()),
            ));
        }
        let asked = self
            .asking
            .front()
            .map(|ask| ask.question.tool_call_id.as_str());
        let calls: Vec<Row> = (self.calls.iter())
            .filter(|call| Some(call.id.as_str()) != asked)
            .map(|call| {
                let elapsed = Duration::from_millis(now.since(call.since));
                let note = Line::raw(Style::Secondary, format!("  {}", duration(elapsed, false)));
                // The spinner stands where the `$` of its finished row will.
                // An agent call turns as an agent does, so the two are never
                // mistaken for each other.
                let prefix = match call.tool {
                    "agent" => format!("{} ", agent_frame(elapsed)),
                    _ => format!("{} ", frame(elapsed)),
                };
                let line = self.call(call, Some(note), &prefix);
                Row::new(
                    0,
                    RowKind::Call {
                        tool: CallTool::of(call.tool),
                        status: CallStatus::Running,
                        artifact: call.output.clone(),
                    },
                    line,
                )
            })
            .collect();
        // Calls take the block after the reply, set apart from the transcript
        // above. The turn's phase shows in the input's top rule, not here.
        if !calls.is_empty() {
            if self.last.is_some_and(|last| last != Spacing::Call) {
                rows.push(Row::new(0, RowKind::Paragraph, Line(Vec::new())));
            }
            rows.extend(calls);
        }
        // Prompts sent while the turn runs wait at the end of the chat, where
        // the turn will read them: numbered when several wait, so a queue
        // reads as a list, and set apart from the rows above it.
        if !self.pending.is_empty() {
            if !rows.is_empty() || self.last.is_some_and(|last| last != Spacing::Text) {
                rows.push(Row::new(0, RowKind::Paragraph, Line(Vec::new())));
            }
            let many = self.pending.len() > 1;
            rows.extend((self.pending.iter().enumerate()).map(|(index, text)| {
                let ordinal = many.then_some(index + 1);
                Row::new(0, RowKind::Queued { ordinal }, waiting(ordinal, text))
            }));
        }
        rows
    }
    /// One blank line before a turn, unless it is the first thing shown or
    /// the row above it is blank already.
    pub fn gap(&mut self) {
        let blank = self.body.last().is_some_and(|row| row.line.0.is_empty());
        if !blank && (self.printed || !self.body.is_empty()) {
            self.row(Line(Vec::new()));
        }
    }
    pub fn note(&mut self, text: &str) {
        for line in text.split('\n') {
            self.note_row(Line::new(Style::Secondary, line));
        }
    }
    /// A note, at the level the transcript shows it.
    pub fn note_row(&mut self, line: Line) {
        self.close_group();
        self.last = None;
        self.append(
            RowKind::Note {
                level: Level::Detail,
            },
            line,
        );
    }
    /// One row of a block of calls: the block the rows since the last row
    /// the user can read fold into when one arrives.
    fn call_row(&mut self, call: &Call, line: Line, elapsed: Option<u64>, attention: bool) {
        let label = match self.meta.described && !call.description.is_empty() {
            true => call.description.clone(),
            false => call.command.lines().next().unwrap_or("").to_owned(),
        };
        let group = self.open_group(Some(&call.id));
        group.calls += 1;
        group.attention |= attention;
        group.elapsed += Duration::from_millis(elapsed.unwrap_or(0));
        if !label.is_empty() {
            group.label = label;
        }
        let kind = RowKind::Call {
            tool: CallTool::of(call.tool),
            status: match attention {
                true => CallStatus::Attention,
                false => CallStatus::Done,
            },
            artifact: call.output.clone(),
        };
        let row = Row::new(0, kind.clone(), line.clone());
        self.block_row(Spacing::Call, kind, line);
        if let Some(group) = self.group.as_mut() {
            group.rows.push(row);
        }
    }
    /// A row of the model's thinking between calls: part of the same block,
    /// which is why it costs no room once the block folds.
    fn think_row(&mut self, line: Line) {
        let kind = RowKind::Call {
            tool: CallTool::Shell,
            status: CallStatus::Done,
            artifact: None,
        };
        let row = Row::new(0, kind.clone(), line.clone());
        self.open_group(None).rows.push(row);
        self.block_row(Spacing::Call, kind, line);
    }
    /// The block the next row of calls belongs to, opened with a call's id
    /// when it has none yet. A block keeps `BLOCK` rows at most: what it
    /// holds so far folds before the next row joins it.
    fn open_group(&mut self, key: Option<&str>) -> &mut Group {
        if self
            .group
            .as_ref()
            .is_some_and(|group| group.rows.len() >= BLOCK)
        {
            self.close_group();
        }
        let start = self.body.len();
        let group = self.group.get_or_insert_with(|| Group {
            start,
            ..Group::default()
        });
        if group.first.is_empty() {
            group.first = key.unwrap_or_default().to_owned();
        }
        group
    }
    /// The block of calls ends: a row the user can read follows it, so the
    /// rows it printed fold into the one row that opens it.
    fn close_group(&mut self) {
        let Some(group) = self.group.take() else {
            return;
        };
        if group.calls == 0 {
            return;
        }
        // The blank that sets the block apart stays where it is; the header
        // takes the place of the calls under it. Without one, the row before
        // the block keeps its spacing, and `block_row` adds the blank.
        let apart = self
            .body
            .get(group.start)
            .is_some_and(|row| row.line.0.is_empty());
        let keep = group.start + usize::from(apart);
        let last = match apart {
            true => Some(Spacing::Call),
            false => group
                .start
                .checked_sub(1)
                .and_then(|index| self.body.get(index))
                .map(|row| row.space),
        };
        self.body.truncate(keep);
        self.body_bytes = (self.body.iter()).map(Row::bytes).sum();
        let key = group_key(&group);
        let header = self.header(&group, self.opened.contains(&key));
        if self.groups.len() >= OUTPUTS {
            self.groups.clear();
            self.folds.clear();
        }
        let kind = RowKind::Call {
            tool: CallTool::Shell,
            status: match group.attention {
                true => CallStatus::Attention,
                false => CallStatus::Done,
            },
            artifact: None,
        };
        let opened = self.opened.contains(&key);
        self.last = last;
        self.block_row(Spacing::Call, kind, header);
        if let Some(row) = self.body.last() {
            self.folds.insert(row.id, key.clone());
        }
        if opened {
            for row in &group.rows {
                self.append(row.kind.clone(), row.line.clone());
            }
        }
        self.groups.insert(key, group);
        self.last = Some(Spacing::Call);
        self.generation = self.generation.wrapping_add(1);
        self.body_gen = self.body_gen.wrapping_add(1);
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
        line
    }
    /// A click on the transcript row `id`: the file a finished call wrote, or
    /// the block of calls a header row folds or opens. `Relay` says the rows
    /// changed under the reader, which is how a folded block comes back and an
    /// open one folds.
    pub fn row_click(&mut self, id: u64) -> Action {
        let Some(row) = self.body.iter().find(|row| row.id == id) else {
            return Action::None;
        };
        if let RowKind::Call {
            artifact: Some(artifact),
            ..
        } = &row.kind
        {
            return Action::View(artifact.clone());
        }
        let Some(key) = self.folds.get(&id).cloned() else {
            return Action::None;
        };
        let was = self.opened.remove(&key);
        if !was {
            if self.opened.len() >= OUTPUTS {
                self.opened.clear();
            }
            self.opened.insert(key.clone());
        }
        self.relay(id, &key, was);
        Action::Relay
    }
    /// Replace the header row `id`, and the rows an open block showed under
    /// it, with the header and the rows the block shows now. The rows from
    /// there on take new ids, in order, and a header among them keeps its
    /// block.
    fn relay(&mut self, id: u64, key: &str, was: bool) {
        let Some(group) = self.groups.get(key).cloned() else {
            return;
        };
        let Some(index) = self.body.iter().position(|row| row.id == id) else {
            return;
        };
        let opened = self.opened.contains(key);
        let shown = match was {
            true => 1 + group.rows.len(),
            false => 1,
        };
        let end = (index + shown).min(self.body.len());
        let mut rows = vec![Row::new(
            0,
            RowKind::Call {
                tool: CallTool::Shell,
                status: match group.attention {
                    true => CallStatus::Attention,
                    false => CallStatus::Done,
                },
                artifact: None,
            },
            self.header(&group, opened),
        )];
        if opened {
            rows.extend(group.rows.iter().cloned());
        }
        let added = rows.len();
        self.folds.remove(&id);
        self.body.splice(index..end, rows);
        let mut moved = BTreeMap::new();
        for (offset, row) in self.body[index..].iter_mut().enumerate() {
            let fresh = self.next_row;
            self.next_row = self.next_row.wrapping_add(1);
            if offset >= added
                && let Some(key) = self.folds.remove(&row.id)
            {
                moved.insert(fresh, key);
            }
            row.id = fresh;
        }
        moved.insert(self.body[index].id, key.to_owned());
        self.folds.extend(moved);
        // The newest user message's first row moves with the rows after it.
        self.user_row = self.user_row.map(|row| match row > index {
            true => (row + added).saturating_sub(end - index),
            false => row,
        });
        self.body_bytes = (self.body.iter()).map(Row::bytes).sum();
        self.body_gen = self.body_gen.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.live_gen = self.live_gen.wrapping_add(1);
        self.last = Some(Spacing::Call);
    }

    /// What `/help` shows: the keys, then the commands, in two columns where
    /// the screen has the room, and what a row does under its name where it
    /// has not. Two spaces part the columns, as in the help text they come
    /// from, and a description breaks at a space, never inside a word.
    pub fn help(&mut self, width: usize) {
        let room = width.saturating_sub(1).max(2);
        let mut headings = lh_core::command::headings();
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
                listed(lh_core::command::keys().collect()),
            ),
            (
                headings.next().unwrap_or("commands"),
                named(
                    (lh_core::command::entries())
                        .map(|(_, usage, what)| (usage, what))
                        .collect(),
                ),
            ),
        ] {
            if self.body.last().is_some() {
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
    /// A row that is neither call nor text: a prompt, a turn's end. The next
    /// call row is not set apart from it.
    pub fn row(&mut self, line: Line) {
        self.close_group();
        self.last = None;
        self.append(RowKind::Paragraph, line);
    }
    /// A transcript block. One blank line separates unlike spacing; rows in
    /// one block stay together.
    pub fn block_row(&mut self, space: Spacing, kind: RowKind, line: Line) {
        if !matches!(kind, RowKind::Call { .. }) {
            self.close_group();
        }
        if self.last.replace(space).is_some_and(|last| last != space) {
            self.append(RowKind::Paragraph, Line(Vec::new()));
        }
        self.append(kind, line);
    }
    /// Add one row to the window, numbering it and trimming what the budget
    /// no longer holds.
    fn append(&mut self, kind: RowKind, line: Line) {
        let id = self.next_row;
        self.next_row = self.next_row.wrapping_add(1);
        if self.body.is_empty() {
            self.window_first = id;
        }
        let space = self.last.unwrap_or_default();
        // The newest user message's first row is the one the top of the
        // transcript pins: a row that follows another of the user's is the
        // same message's next line.
        let user = matches!(kind, RowKind::User)
            && self
                .body
                .last()
                .is_none_or(|row| !matches!(row.kind, RowKind::User));
        self.body_bytes += (line.0.iter()).map(|(_, text)| text.len()).sum::<usize>();
        self.body.push(Row {
            id,
            kind,
            line,
            links: Vec::new(),
            space,
        });
        if user {
            self.user_row = Some(self.body.len() - 1);
        }
        self.live_gen = self.live_gen.wrapping_add(1);
        self.trim();
    }
    /// A transcript block that carries the links its text holds.
    fn append_links(&mut self, kind: RowKind, mut row: Row) {
        let line = std::mem::replace(&mut row.line, Line(Vec::new()));
        let links = std::mem::take(&mut row.links);
        self.block_row(Spacing::Text, kind, line);
        if let Some(row) = self.body.last_mut() {
            row.links = links;
        }
    }
    /// Keep only what the window budget holds: the oldest rows leave, and the
    /// row the top pins moves up with them. How many left is `earlier`'s one
    /// note, never a row of the window: a note that went through the window
    /// would trim itself.
    fn trim(&mut self) {
        let mut drop = 0;
        let mut bytes = self.body_bytes;
        while drop + 1 < self.body.len() && bytes > self.budget() {
            bytes -= self.body[drop].bytes();
            drop += 1;
        }
        if drop == 0 {
            return;
        }
        self.body.drain(..drop);
        self.head = self.head.saturating_sub(drop);
        self.body_bytes = bytes;
        self.body_gen = self.body_gen.wrapping_add(1);
        self.dropped = self.dropped.saturating_add(drop as u64);
        self.window_first = match self.body.get(self.head) {
            Some(row) => row.id.max(self.window_first),
            None => self.next_row,
        };
        self.user_row = self.user_row.and_then(|index| index.checked_sub(drop));
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// The one note at the top of the window that says how many rows the
    /// budget dropped, so a reader knows the transcript is not the whole log.
    /// Rows read back from before the window stand in its place.
    pub fn earlier(&self) -> Option<Line> {
        (self.dropped > 0 && self.head == 0).then(|| {
            let rows = usize::try_from(self.dropped).unwrap_or(usize::MAX);
            let text = format!("{} left this view", plural(rows, "earlier row"));
            Line::raw(Style::Secondary, text)
        })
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
    pub fn alert(&mut self, text: &str) {
        self.close_group();
        self.last = None;
        self.append(
            RowKind::Note {
                level: Level::Warning,
            },
            Line::new(Style::Accent, text),
        );
    }
    /// Streamed text is printed a whole logical row at a time, so the grid
    /// wraps it and a page reflows it. The unfinished line stays live. Blank
    /// lines at the start and end of a block are dropped, and runs of them
    /// kept as one.
    pub fn stream(&mut self, style: Style, text: &str) {
        if style != self.stream_style {
            self.flush();
            self.stream_style = style;
        }
        // The record completes the text as it was sent, newlines and all,
        // so what streamed is kept as it came, not as it shows.
        self.streamed_text.push_str(text);
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                let line = std::mem::take(&mut self.stream);
                self.line(line);
            }
            self.stream.push_str(&safe(part));
        }
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    pub fn line(&mut self, text: String) {
        // A blank row inside a fence is the code's own, not a paragraph break.
        let blank = text.trim().is_empty() && !self.blocks.fenced();
        let rows = self.blocks.push(&text, self.stream_style);
        for row in rows {
            self.text_row(row);
        }
        if blank {
            self.blank |= self.begun;
        }
    }
    /// One row of reply text, with the blank row a block's end asked for.
    fn text_row(&mut self, row: Row) {
        if std::mem::take(&mut self.blank) {
            self.append(RowKind::Paragraph, Line(Vec::new()));
        }
        self.begun = true;
        let kind = row.kind.clone();
        self.append_links(kind, row);
    }
    pub fn flush(&mut self) {
        let text = std::mem::take(&mut self.stream);
        self.line(text);
        for row in self.blocks.flush() {
            self.text_row(row);
        }
        (self.begun, self.blank) = (false, false);
        self.blocks = Blocks::default();
        self.live_gen = self.live_gen.wrapping_add(1);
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
            self.block_row(
                Spacing::User,
                RowKind::User,
                Line::raw(Style::User, safe(line)),
            );
        }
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
        let text = lh_core::text::suffix(&text, INPUT_LIMIT).to_owned();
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
        self.note_row(line);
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
    /// A turn another view of the session runs: shown as running here, timed
    /// from the record's own clock, which the turn wrote.
    /// A turn another view of the session runs: shown as running here from
    /// the mark the record's own clock gives it.
    pub fn running(&mut self, since: Moment) {
        self.activity = Some(self.working());
        self.since = Some(since);
        self.following = true;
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
    pub fn unanswered(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let note = "  no result: it may have run";
            let note = Line::raw(Style::Accent, note.into());
            let line = self.call(&call, Some(note), "$ ");
            self.call_row(&call, line, None, true);
        }
    }

    /// Reasoning streams in: the activity says so, and the trace stays in
    /// the log, for the editor, never on the screen.
    pub fn think(&mut self) {
        if !self.streamed {
            self.activity = Some(if self.compacting {
                self.working()
            } else {
                "thinking"
            });
        }
    }
    pub fn message(&mut self, message: &Message, now: Moment) {
        match message.role {
            Role::System => {}
            // As `:compact` shows it: a turn that starts with the note.
            Role::User if message.prompt == Some(conversation::Prompt::Compact) => {
                self.gap();
                self.note(COMPACTING)
            }
            Role::User if message.prompt == Some(conversation::Prompt::Resume) => {
                self.gap();
                self.note(RESUMING)
            }
            Role::User => self.user(message.content.as_deref().unwrap_or("")),
            Role::Assistant => {
                self.model_stopped();
                let streamed = std::mem::take(&mut self.streamed_text);
                match message.content.as_deref() {
                    Some(text) if !self.streamed => self.stream(Style::Plain, text),
                    // The record is what the turn kept. What the stream did
                    // not reach — a line that failed to land, a reader that
                    // joined as the turn closed — follows what it did,
                    // instead of being dropped with the stream.
                    Some(text) => {
                        if let Some(rest) = text.strip_prefix(streamed.as_str())
                            && !rest.is_empty()
                        {
                            self.stream(Style::Plain, rest);
                        }
                    }
                    None => {}
                }
                self.flush();
                self.streamed = false;
                for call in &message.tool_calls {
                    let mut shown = Call {
                        id: call.id.clone(),
                        description: String::new(),
                        command: "?".into(),
                        input: None,
                        output: None,
                        view: false,
                        tool: "shell",
                        since: now,
                        why: None,
                    };
                    match call.tool(true, true, true) {
                        Ok(Tool::Shell(a)) => {
                            (shown.command, shown.description) = (a.command, a.description);
                            (shown.input, shown.output, shown.view) = (a.input, a.output, a.view);
                        }
                        Ok(Tool::Mcp(a)) => {
                            shown.command = conversation::mcp_text(&a);
                            (shown.description, shown.output) = (a.description, a.output);
                            shown.tool = "mcp";
                        }
                        Ok(Tool::Agent(a)) => {
                            shown.command = conversation::agent_text(&a.action);
                            (shown.description, shown.output) = (a.description, a.output);
                            shown.tool = "agent";
                        }
                        Err(_) => {}
                    }
                    self.calls.push(shown);
                }
            }
            Role::Tool => {
                let index = self
                    .calls
                    .iter()
                    .position(|call| Some(&call.id) == message.tool_call_id.as_ref());
                let call = index.map(|i| self.calls.remove(i)).unwrap_or(Call {
                    id: String::new(),
                    description: String::new(),
                    command: "?".into(),
                    input: None,
                    output: None,
                    view: false,
                    tool: "shell",
                    since: now,
                    why: None,
                });
                self.result(&call, message);
            }
        }
    }
    /// A finished call: `$`, then the model's description or the command,
    /// then metadata, all in secondary. The output itself stays in the file
    /// and is never printed. A status other than success needs attention.
    pub fn result(&mut self, call: &Call, message: &Message) {
        let result = message.result.as_ref();
        let fine = result.is_some_and(|r| match r.status {
            conversation::Status::Exited => r.exit_code == Some(0),
            conversation::Status::Edited => true,
            _ => false,
        });
        // Success is quiet: only another exit code is shown.
        let exited = result.is_some_and(|r| r.status == conversation::Status::Exited);
        let style = if fine {
            Style::Secondary
        } else {
            Style::Accent
        };
        // The text is a headline and notes, a blank line, then the output.
        let mut note: Vec<(Style, String)> = Vec::new();
        note.extend(
            result
                .map(|r| (style, safe(&r.headline())))
                .filter(|_| !(fine && exited)),
        );
        // A view call's file, or why it has none.
        note.extend(
            message
                .files
                .iter()
                .map(|file| (Style::Secondary, safe(&file.label()))),
        );
        // The rule that asked or denied.
        note.extend((call.why.as_deref()).map(|why| (Style::Secondary, safe(why))));

        if let Some(why) = result
            .and_then(|r| r.error.as_deref())
            .filter(|_| fine && exited)
        {
            note.push((Style::Accent, safe(&format!("no file: {why}"))));
        }
        // A call under a tenth of a second shows no time; the record keeps it.
        if let Some(ms) = result.and_then(|r| r.elapsed_ms).filter(|ms| *ms >= 100) {
            note.push((Style::Secondary, duration(Duration::from_millis(ms), true)));
        }
        let note = (!note.is_empty()).then(|| {
            let mut line = Line::raw(Style::Secondary, "  ".into());
            line.0.extend(Line::parts(note).0);
            line
        });
        // The row a click opens this call's output from: its kind names the
        // file, and the row keeps no other mark of it.
        let line = self.call(call, note, "$ ");
        let elapsed = result.and_then(|r| r.elapsed_ms);
        self.call_row(call, line, elapsed, !fine);
    }
    pub fn update(&mut self, event: Event, now: Moment) {
        match event {
            Event::Record(record) => self.record_event(record, now),
            Event::Requested => {
                if self.activity.is_some()
                    && !matches!(self.activity, Some("cancelling" | "interrupting"))
                {
                    self.model_activity = Some(ModelActivity::Requested);
                    self.streamed = false;
                }
            }
            Event::Generating => {
                if self.model_activity.is_some() {
                    self.model_activity = Some(ModelActivity::Generating);
                }
            }
            Event::Text { content } => {
                self.activity = Some(self.working());
                self.streamed = true;
                self.stream(Style::Plain, &content);
            }
            Event::Reasoning { .. } => self.think(),
            // Only the web client receives these: the terminal UI shows a
            // command's effect on its status line, and asks through its own
            // channel.
            Event::Note { content } => self.note(&content),
            Event::Approval { .. }
            | Event::Control { .. }
            | Event::Resolved { .. }
            | Event::Returned { .. } => {}
            Event::Reset => {
                self.model_stopped();
                self.flush();
                self.streamed_text.clear();
                self.streamed = false;
                self.calls.clear();
                self.answered();
            }
            Event::Warning { content } => self.message = safe(&content),
            Event::Dropped => {
                self.flush();
                self.streamed_text.clear();
                self.streamed = false;
                self.note("dropped: the retry starts over");
            }
            Event::Compacting => {
                self.flush();
                self.compacting = true;
                self.activity = Some(self.working());
                self.note(COMPACTING);
            }
            Event::Compacted { removed, failure } => {
                self.flush();
                self.compacting = false;
                self.activity = Some(self.working());
                match failure.error {
                    None => {
                        self.usage.last = None;
                        let messages = plural(removed, "message");
                        self.note(&format!("compacted: {messages} removed"));
                    }
                    Some(error) => {
                        self.alert(&format!("compaction failed: {error}"));
                        if let Some(detail) = &failure.detail {
                            self.note(detail);
                        }
                    }
                }
            }
        }
    }
    /// A record, as the turn appends it or as a replay reads it back: both
    /// fold usage the same way, so a resumed session shows its times, speed,
    /// and cost.
    pub fn record_event(&mut self, record: Record, now: Moment) {
        let live = !self.replaying;
        match record {
            Record::Started { .. } => {
                self.model_stopped();
                self.turn = UsageTotal::default();
                if live {
                    self.activity = Some(self.working());
                }
            }
            Record::Attempt(attempt) => {
                self.model_stopped();
                attempt.count(&mut self.usage);
                attempt.count(&mut self.turn);
                match live {
                    true => self.unsent(attempt.unsent_thinking),
                    false => self.unsent = attempt.unsent_thinking,
                }
                // What the model reasoned before its answer began: it reads
                // between the calls, and folds with them.
                if attempt.error.is_none()
                    && let Some(ms) = attempt.thinking()
                {
                    self.flush();
                    let text = format!("Thinking {}", duration(Duration::from_millis(ms), false));
                    self.think_row(Line::raw(Style::Secondary, text));
                }
                if live && attempt.retry_ms.is_some() {
                    self.activity = Some("retrying");
                    self.message = attempt.error.unwrap_or("retry".into());
                }
            }
            Record::Warm(warm) => {
                warm.count(&mut self.warming_usage);
                self.warm_requests = self.warm_requests.saturating_add(1);
            }
            Record::Message { message } => {
                let prompt = message.role == Role::User && message.prompt.is_some();
                if live && message.typed() {
                    let text = message.content.as_deref().unwrap_or("");
                    self.entered(text);
                } else if !(live && prompt) {
                    // Live, a compaction says so itself; a resume prompt is
                    // the harness's, not the user's.
                    self.message(&message, now);
                }
            }
            Record::Edit { .. } if !live => {
                self.flush();
                self.calls.clear();
                self.usage.last = None;
                self.note("edited");
            }
            Record::Done {
                outcome,
                error,
                detail,
                ms,
                ..
            } => {
                self.model_stopped();
                self.flush();
                self.end(outcome, error.as_deref(), ms);
                // The shared owner sends typed failure details in Done;
                // there is no in-process Error with facts to print later.
                if let Some(detail) = detail {
                    self.note(&detail);
                }
                if live {
                    // The end of a turn makes an unanswered call one that may
                    // have run; only then is its row drawn.
                    self.unanswered();
                    self.unfollowed();
                }
            }
            Record::Policy(policy) if policy.decision != Some(lh_core::policy::Action::Allow) => {
                let call = (self.calls.iter_mut()).find(|call| call.id == policy.tool_call_id);
                if let Some(call) = call {
                    call.why = policy.why;
                }
            }
            Record::Edit { .. }
            | Record::Policy(_)
            | Record::Settings(_)
            | Record::Trace(_)
            | Record::Frame(_)
            | Record::Child { .. } => {}
        }
    }
    /// The bell and the notification that names the session and `event`,
    /// never the command: notification centers keep what they show, and a
    /// command can hold a secret. The bytes are raw OSC 777; a host that must
    /// wrap them wraps them.
    pub fn notify(&mut self, event: &str) {
        let osc = self.osc(event);
        self.notification.push('\x07');
        self.notification.push_str(&osc);
    }
    /// The OSC 777 body alone: a `;` would end the session's field early.
    pub fn osc(&self, event: &str) -> String {
        let session = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        format!(
            "\x1b]777;notify;lh;{event} ({})\x07",
            safe(session).replace(';', ",")
        )
    }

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

    /// Show the newest records of a session as they first showed, and offer
    /// its prompts as history. `followed` is the mark of a turn the records
    /// leave running, on this view's clock.
    pub fn replay(
        &mut self,
        local: &mut Local,
        history: &Replay<'_>,
        now: Moment,
        followed: Option<Moment>,
        program: &Program,
    ) {
        self.reset_transcript();
        local.repaint = true;
        self.model_stopped();
        self.banner(local, program);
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
        for record in history.tail {
            self.record_event(record.clone(), now);
        }
        self.replaying = false;
        // A turn still running has calls without their results yet; only the
        // end of a turn makes an unanswered call one that may have run.
        if !history.open && followed.is_none() {
            self.unanswered();
        }
        self.usage = history.usage.clone();
        // The bounded tail can omit refresh records. Replace its partial
        // fold with the authoritative whole-log totals, never add them.
        self.warming_usage = history.warming.clone();
        self.warm_requests = history.warm_requests;
        match followed {
            Some(since) => self.running(since),
            None => self.unfollowed(),
        }
    }

    /// The rows `records` build on a canvas of their own: what a replay of a
    /// log starting at them would show, so a backfill and a replay cannot
    /// drift apart (D19). The canvas keeps no banner and no counts, and no
    /// width is known to it.
    pub fn fold(&self, records: &[Record], now: Moment) -> Vec<Row> {
        let mut canvas = Core {
            meta: self.meta.clone(),
            ..Core::default()
        };
        canvas.replaying = true;
        canvas.opened = self.opened.clone();
        for record in records {
            canvas.record_event(record.clone(), now);
        }
        canvas.replaying = false;
        std::mem::take(&mut canvas.body)
    }

    pub fn select(&mut self, local: &mut Local, now: Moment) {
        local.scroll = 0;
        self.pending.clear();
        self.agents.clear();
        self.warming = warming::Status::default();
        self.warming_usage = UsageTotal::default();
        self.warm_requests = 0;
        self.log_failed = false;
        local.selection = None;
        self.update(Event::Reset, now);
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
        // What the old session showed here: its compaction, its error, its
        // list and its question. The draft stays, as it was typed.
        self.compacting = false;
        self.message.clear();
        local.pick = None;
        local.confirm = None;
        self.prompt.forget();
    }

    /// Show the checked presentation and retain its exact authority target.
    /// Closing this view cannot approve or cancel that question.
    pub fn ask_display(&mut self, local: &Local, mut question: Question, now: Moment) {
        let label = question
            .child
            .as_deref()
            .map_or(String::new(), |child| format!("child {} · ", safe(child)));
        question.details = format!("{label}{}", question.details);
        question.why = lh_core::text::escape(&question.why, &[]);
        let ready = now.after(GUARD);
        self.asking.push_back(Ask {
            question,
            live: true,
            ready,
        });
        // Only the first question is a new call for the user's attention:
        // the rest wait behind it, already shown beside it as queued calls.
        if self.asking.len() == 1 {
            self.show(local, now);
            if self.meta.notify {
                self.notify("approval waiting");
            }
        }
    }
    /// Present the next question after any blocking answer call returns.
    pub fn show(&mut self, _local: &Local, now: Moment) {
        self.flush();
        let Some(ask) = self.asking.front_mut() else {
            return;
        };
        // A question never enters the transcript. The strip keeps its first
        // row and its keys, and gives up the details between them on a short
        // screen.
        (ask.live, ask.ready) = (true, now.after(GUARD));
    }
    /// An answer in another view resolves this exact call. Keep unrelated
    /// descendant questions and redraw the next one without treating any
    /// buffered key as its answer.
    pub fn resolved(&mut self, local: &Local, run: u64, id: u64, now: Moment) {
        let matches = |ask: &Ask| ask.question.run == run && ask.question.id == id;
        let first = self.asking.front().is_some_and(matches);
        self.asking.retain(|ask| !matches(ask));
        if first {
            self.show(local, now);
        }
    }
    /// A request's observed phase, never a stand-in for a busy turn: a call
    /// the request made names it `tooling`, or `agenting` while one of them
    /// waits on a child, and the top rule carries it.
    pub fn phase(&self, elapsed: Option<Duration>) -> Option<String> {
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
        let spinner = self.spinner(elapsed)?;
        Some(match elapsed {
            Some(elapsed) => format!("{spinner} {activity} {}", duration(elapsed, false)),
            None => format!("{spinner} {activity}"),
        })
    }
    /// The spinner and the clock, without the word: what the top rule shows
    /// when the row is too narrow for the word.
    pub fn timed(&self, elapsed: Option<Duration>) -> Option<String> {
        let elapsed = elapsed?;
        Some(format!(
            "{} {}",
            self.spinner(Some(elapsed))?,
            duration(elapsed, false)
        ))
    }
    /// The spinner alone: what the top rule keeps of the phase when the row
    /// is too narrow for its word and its clock.
    pub fn spinner(&self, elapsed: Option<Duration>) -> Option<String> {
        if !self.asking.is_empty() {
            return None;
        }
        Some(elapsed.map_or(FRAMES[0], frame).to_string())
    }
    /// What the rules say a click does: the turn's phase cancels it, and a
    /// count of the prompt's hidden rows moves the cursor to that end.
    pub fn rule_hits(
        &self,
        elapsed: Option<Duration>,
        line: &Line,
        count: usize,
        bottom: bool,
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        let phase = [
            self.phase(elapsed),
            self.timed(elapsed),
            self.spinner(elapsed),
        ]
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
    pub fn badge_hit(&self, line: &Line) -> Vec<Hit> {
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
    /// The prompt's rows, at most `cap`: the window holds real rows only, the
    /// cursor's row among them, and the first row it shows. The rows it hides
    /// are the top rule's to count.
    pub fn prompt_rows(&self, width: usize, cap: usize) -> (Vec<Line>, usize, usize, usize, usize) {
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
        // As many rows above the cursor as fit, never past the first or last,
        // and the rows the reader scrolled away from the cursor.
        let follow = (row + 1).saturating_sub(cap).min(total - cap);
        let start = follow.saturating_sub(prompt.scroll).min(total - cap);
        let shown: Vec<Line> = (rows[start..start + cap].iter())
            .map(|text| Line::raw(Style::Plain, text.clone()))
            .collect();
        (shown, row - start, column, start, total)
    }
    /// The status line's tokens, in display order, each with the rank that
    /// says what a narrow line gives up first. A terminal joins them and
    /// clips; a page drops the lowest-ranked ones and shows the rest.
    pub fn status_tokens(&self, pick_open: bool) -> Vec<Token> {
        let mut parts: Vec<Token> = Vec::new();
        if !self.message.is_empty() {
            parts.push(Token {
                text: self.message.clone(),
                style: Style::Accent,
                action: None,
                rank: 1,
            });
        }
        parts.push(Token {
            text: safe(&self.meta.head),
            style: Style::Secondary,
            action: None,
            rank: 4,
        });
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
        parts.extend(context.map(|text| Token {
            text,
            style: Style::Secondary,
            action: None,
            rank: 2,
        }));
        // No cost before this session or a child reports one, and none at
        // all when the profile gives no rates: zero is noise.
        if self.meta.cost
            && (filled.is_some()
                || self.warming_usage.priced
                || self.warming_usage.unpriced
                || self.children.priced
                || self.children.unpriced)
        {
            let mut total = self.usage.clone();
            total.spent(&self.warming_usage);
            total.spent(&self.children);
            parts.extend(total.cost().map(|cost| Token {
                text: cost,
                style: Style::Secondary,
                action: None,
                rank: 3,
            }));
        }
        let warming = match self.warming.state {
            warming::State::Inactive => None,
            warming::State::Scheduled => Some("cache warm scheduled"),
            warming::State::Refreshing => Some("cache warming"),
        };
        parts.extend(warming.map(|text| Token {
            text: text.into(),
            style: Style::Secondary,
            action: None,
            rank: 2,
        }));
        if self.log_failed {
            parts.push(Token {
                text: lh_core::authority::LOG_FAILED.into(),
                style: Style::Accent,
                action: None,
                rank: 1,
            });
        }
        // Every call is allowed: the line names it as long as it shows
        // anything, in the accent, never inside the profile's words.
        if self.meta.auto {
            parts.push(Token {
                text: "auto".into(),
                style: Style::Accent,
                action: None,
                rank: 1,
            });
        }
        if self.meta.http {
            parts.push(Token {
                text: "HTTP allowed".into(),
                style: Style::Accent,
                action: None,
                rank: 1,
            });
        }
        if !self.pending.is_empty() && self.prompt.text.trim().is_empty() && !pick_open {
            parts.push(Token {
                text: "enter interrupts and sends queued".into(),
                style: Style::Secondary,
                action: None,
                rank: 2,
            });
        }
        parts
    }
    /// The turn's phase and clock as a page shows it: the token a click
    /// cancels the turn from, as the terminal's phase in its top rule is.
    /// Never given up on a narrow line.
    pub fn phase_token(&self, elapsed: Duration) -> Option<Token> {
        let word = self.phase_word()?;
        Some(Token {
            text: format!("{word} {}", duration(elapsed, false)),
            style: Style::Secondary,
            action: Some("cancel"),
            rank: 0,
        })
    }
    /// The status line in `width` columns: the tokens joined in display
    /// order, the highest rank dropped until they fit.
    pub fn status(&self, width: usize, pick_open: bool) -> Line {
        let mut parts = self.status_tokens(pick_open);
        loop {
            let used: usize = parts.iter().map(|part| columns(&part.text) + 3).sum();
            if used.saturating_sub(3) <= width || parts.len() == 1 {
                let parts = parts.into_iter().map(|part| (part.style, part.text));
                return Line::parts(parts).clip(width);
            }
            let drop = (0..parts.len())
                .max_by_key(|&index| parts[index].rank)
                .unwrap_or(0);
            parts.remove(drop);
        }
    }
    /// The row above the input: three rule cells, the turn's phase when a
    /// request is out, then rules to the end.
    pub fn top_rule(&self, width: usize, elapsed: Option<Duration>) -> Line {
        self.top_rule_until(width, elapsed, width)
    }
    /// `top_rule`, with the phase stopping before `until`, the column the
    /// prompt's count takes: the count keeps the row's middle.
    pub fn top_rule_until(&self, width: usize, elapsed: Option<Duration>, until: usize) -> Line {
        let mut text = String::from("───");
        if let Some(phase) = self.phase(elapsed) {
            // One rule cell stays at the end, so the row still reads as one.
            let room = until.saturating_sub(columns(&text) + 2);
            // A narrow row gives up the word first, then the clock, and
            // keeps the spinner as long as it has a cell: no form is ever cut
            // in half.
            let phase = [Some(phase), self.timed(elapsed), self.spinner(elapsed)]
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
    pub fn fits_more(&self, width: usize, above: usize, below: usize) -> bool {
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
    pub fn top_rule_counted(
        &self,
        width: usize,
        elapsed: Option<Duration>,
        above: usize,
        more: bool,
    ) -> Line {
        if above == 0 {
            return self.top_rule(width, elapsed);
        }
        // A space on each side keeps the count clear of the rule cells. A
        // label the row cannot hold whole is not drawn, so what a click finds
        // is always what the row says.
        let label = count_label('\u{2191}', above, more);
        let span = columns(&label);
        if span > width {
            return self.top_rule(width, elapsed);
        }
        let at = (width - span) / 2;
        // The phase stops a rule cell short of the count.
        let rule = self.top_rule_until(width, elapsed, at.saturating_sub(1));
        let cells: Vec<char> = rule.text().chars().collect();
        if at + span > cells.len() {
            return self.top_rule(width, elapsed);
        }
        let mut text: String = cells[..at].iter().collect();
        text.push_str(&label);
        text.extend(cells[at + span..].iter());
        Line::raw(Style::Accent, text)
    }
    /// The row under the input: the session's name, or its id, at the end,
    /// never wider than the screen.
    pub fn bottom_rule(&self, width: usize) -> Line {
        let name = self.meta.name.as_deref().unwrap_or(&self.meta.id);
        let badge = format!(" {} ", safe(name));
        let badge = clip(&badge, width.saturating_sub(4).max(1));
        let rules = width.saturating_sub(columns(&badge) + 3);
        Line::raw(Style::Accent, "─".repeat(rules))
            .and(Style::Name, badge)
            .and(Style::Accent, "─".repeat(3))
            .clip(width)
    }
    /// The bottom rule, with the prompt's rows out of sight under the input
    /// counted on the middle of the row: the count is centred on the whole
    /// line, the session's name giving way to it, so it lines up with the
    /// count above the input.
    pub fn bottom_rule_counted(&self, width: usize, below: usize, more: bool) -> Line {
        let line = self.bottom_rule(width);
        if below == 0 {
            return line;
        }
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
        // A row too narrow for the count beside the closing rule cells keeps
        // the plain rule: nothing is drawn wider than the screen.
        let Some(after) = rules.checked_sub(at + span) else {
            return line;
        };
        let text = format!(
            "{}{}{}",
            "\u{2500}".repeat(at),
            label,
            "\u{2500}".repeat(after)
        );
        Line::raw(Style::Accent, text)
            .and(Style::Name, badge)
            .and(Style::Accent, "\u{2500}".repeat(3))
    }
    /// The session's working children, one row each: the agent spinner in the
    /// secondary color a call's spinner takes, then the child's name, what it
    /// is doing, and how long, and a click on the row that opens it; then how
    /// many are out of sight, count first.
    pub fn children(
        &self,
        now: Moment,
        elapsed: Option<Duration>,
        width: usize,
        room: usize,
    ) -> Vec<(Line, Click)> {
        let working: Vec<&Child> = (self.agents.iter()).filter(|child| child.busy).collect();
        let count = working.len();
        let room = room.min(4);
        if room == 0 || count == 0 {
            return Vec::new();
        }
        let show = room.saturating_sub(usize::from(count > room));
        let spinner = agent_frame(elapsed.unwrap_or_default());
        let mut rows: Vec<(Line, Click)> = (working.iter().take(show))
            .map(|child| {
                let mut line = Line::raw(Style::Secondary, format!("{spinner} "))
                    .and(Style::Accent, safe(&child.name));
                let activity = child.activity.unwrap_or("working");
                let mut said = format!(" \u{b7} {activity}");
                if let Some(since) = child.since {
                    let ran = Duration::from_millis(now.since(since));
                    said.push_str(&format!(" \u{b7} {}", duration(ran, false)));
                }
                line = line.and(Style::Secondary, said).clip(width);
                (line, Click::Child(child.id.clone()))
            })
            .collect();
        if show < count {
            let more = format!("{} more agents", count - show);
            rows.push((
                Line::raw(Style::Secondary, more).clip(width),
                Click::Session,
            ));
        }
        rows
    }
    /// The way back to the newest row, while scrolled back: a piece of its
    /// own, the secondary color behind the foreground's words, only as wide
    /// as the words it holds.
    pub fn scrolled(&self, width: usize) -> Line {
        let key = self
            .keys
            .first(Bound::ScrollLatest)
            .map_or_else(|| "ctrl+down".to_owned(), |key| key.name());
        let text = format!("\u{2193} latest message \u{b7} {key}");
        Line::raw(Style::Badge, text).clip(width)
    }
    /// The rows pinned under the transcript, what a click on each does, and
    /// the cursor's place among them.
    pub fn pinned(
        &self,
        local: &Local,
        now: Moment,
        elapsed: Option<Duration>,
        height: usize,
    ) -> Pinned {
        let width = local.limit();
        // The status line is the last row, and a question that waits for an
        // answer is never dropped.
        let status = usize::from(height > 1);
        // The rules, one prompt row, and the status line have rows of their
        // own; the question takes what is left of a short screen.
        let approval = self.approval(width, height.saturating_sub(4), local.confirm.as_ref());
        let mut picker = match &local.pick {
            Some(pick) => pick.rows(width, (height / 2).max(2)),
            None => Vec::new(),
        };
        // The prompt takes at most half the screen, and what the rest leaves.
        // A blank row sets the whole block, rules and all, off from the
        // transcript above it.
        let fixed = status + approval.len() + 3 + picker.len();
        let room = height.saturating_sub(fixed);
        let (mut prompt, mut row, column, mut above, total) =
            self.prompt_rows(width, (height / 2).max(3).min(room.max(1)));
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
        // A cost question of this view's own stands over an approval: its
        // hints answer it, and name no approval.
        let asked = match local.confirm {
            Some(_) => None,
            None => self.asking.front().map(|ask| ask.question.id),
        };
        let mut strip: Vec<(Line, Vec<Hit>)> = (approval.into_iter())
            .map(|line| {
                let hits = answers(&line, asked);
                (line, hits)
            })
            .collect();
        let room = height.saturating_sub(fixed + usize::from(local.scroll > 0));
        strip.extend((self.children(now, elapsed, width, room).into_iter()).map(
            |(line, click)| {
                let hits = vec![Hit {
                    start: 0,
                    end: width,
                    click,
                }];
                (line, hits)
            },
        ));
        if local.scroll > 0 && strip.len() + fixed < height {
            let line = self.scrolled(width);
            let hits = vec![Hit {
                start: 0,
                end: line.text().len(),
                click: Click::Latest,
            }];
            strip.push((line, hits));
        }
        let below = total.saturating_sub(above + prompt.len());
        // A strip row of its own already sets the block off: the way back
        // from a scroll is mostly blank, so a blank above it reads as two.
        let gap = usize::from(strip.is_empty());
        let mut row = gap + strip.len() + 1 + row;
        // The picker's last row is its count, which a click does not act on.
        let items = picker.len().saturating_sub(1);
        let pick = local.pick.as_ref().map(|pick| (pick, (height / 2).max(2)));
        let mut rows = Vec::new();
        let mut hits: Vec<Vec<Hit>> = Vec::new();
        let mut add = |line: Line, line_hits: Vec<Hit>| {
            rows.push(line);
            hits.push(line_hits);
        };
        for _ in 0..gap {
            add(Line(Vec::new()), Vec::new());
        }
        for (line, line_hits) in strip {
            add(line, line_hits);
        }
        // One row's tightness is the other's: both counts say `more` or
        // neither does, and the two stay in one column.
        let more = self.fits_more(width, above, below);
        let top = self.top_rule_counted(width, elapsed, above, more);
        let top_hits = self.rule_hits(elapsed, &top, above, false);
        add(top, top_hits);
        for line in prompt {
            add(line, Vec::new());
        }
        let bottom = self.bottom_rule_counted(width, below, more);
        let mut bottom_hits = self.rule_hits(elapsed, &bottom, below, true);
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
            add(self.status(width, local.pick.is_some()), Vec::new());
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
    /// The pinned rows, the cursor's row and column: the strip, the framed
    /// input, the picker, and the status line as the last row.
    pub fn input(
        &self,
        local: &Local,
        now: Moment,
        elapsed: Option<Duration>,
        height: usize,
    ) -> (Vec<Line>, usize, usize) {
        let pinned = self.pinned(local, now, elapsed, height);
        (pinned.rows, pinned.row, pinned.column)
    }
    /// The rows that open a session: a logo with the program and version, the
    /// session and its launcher beside it when the screen has room, inset two
    /// cells at each side and set off by a blank row over and under it; else
    /// the same facts on one row after the name's own glyphs, with the one
    /// blank row that sets the transcript apart. The note that says how many
    /// rows left the window follows it, once.
    pub fn banner(&self, local: &mut Local, program: &Program) {
        local.head = match self.big_banner(local, program) {
            Some(rows) => {
                let mut head = vec![Line(Vec::new())];
                head.extend(rows);
                head
            }
            None => vec![self.small_banner(program)],
        };
        local.head.push(Line(Vec::new()));
        local.head.extend(self.earlier());
    }
    /// The facts the banner shows, one to a row: the program and its version,
    /// the session's name and id, and the launcher its commands run through.
    fn facts(&self, program: &Program) -> [Line; 3] {
        let title = Line(vec![
            (Style::Plain, safe(program.title)),
            (Style::Secondary, format!(" v{}", program.version)),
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
    fn big_banner(&self, local: &Local, program: &Program) -> Option<Vec<Line>> {
        let facts = self.facts(program);
        let widest = (facts.iter())
            .map(|line| columns(&line.text()))
            .max()
            .unwrap_or(0);
        let fits = local.width >= BANNER_SIDE * 2 + LOGO_WIDTH + LOGO_GAP + widest
            && local.height >= BANNER_MIN_HEIGHT;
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
    fn small_banner(&self, program: &Program) -> Line {
        let mut parts = vec![(Style::Plain, safe(program.name))];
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
    /// Build the whole frame from the window this core keeps: the wrapped
    /// banner, the wrapped body, the visible rows, the sticky user row, the
    /// pinned input block, the cursor, and the viewport facts a read back
    /// needs. No body comes from outside: the width is the only thing this
    /// projection needs, and it lives in `local`.
    pub fn frame(&self, local: &mut Local, now: Moment, program: &Program) -> Frame {
        let elapsed = self
            .since
            .map(|since| Duration::from_millis(now.since(since)));
        let width = local.width.clamp(1, 1000);
        let height = local.height.clamp(2, 500);
        local.width = width;
        local.height = height;
        self.banner(local, program);
        local.wrap(self);
        let head_len = local.head_rows.len();
        // The live rows wrap where the body does, so nothing moves when one
        // lands in the transcript.
        let tail = grid::rows(&self.tail(now), local.limit());
        let pinned = self.pinned(local, now, elapsed, height);
        let (below, row, column, below_hits) =
            (pinned.rows, pinned.row, pinned.column, pinned.hits);
        let pinned_len = below.len().min(height);
        let mut body: Vec<&Line> = local.head_rows.iter().chain(local.rows.iter()).collect();
        body.extend(tail.iter());
        let total = body.len();
        // A reader scrolled back keeps the rows being read: what the turn
        // added under them since the last frame moves the offset with it.
        // A new width or a window that moved its rows reflows everything,
        // and nothing is carried over it.
        let layout = (self.body_gen, local.wrap_width);
        if local.scroll > 0 && local.seen.1 == layout {
            local.scroll = (local.scroll + total).saturating_sub(local.seen.0);
        }
        local.seen = (total, layout);
        let mut viewport = height.saturating_sub(pinned_len);
        let mut scroll = local.scroll.min(total.saturating_sub(viewport));
        let mut sticky = sticky_at(local.user_screen, total, viewport, scroll);
        if sticky.is_some() {
            viewport -= 1;
            scroll = scroll.min(total.saturating_sub(viewport));
            sticky = sticky_at(local.user_screen, total, viewport, scroll);
        }
        local.scroll_max = total.saturating_sub(viewport);
        local.scroll = scroll;
        let wants = scroll > 0 && scroll + viewport >= total;
        let from = total.saturating_sub(viewport + scroll);
        local.shown = (from, viewport);
        local.sticky = sticky;
        let width = usize::from(width as u16).max(1);
        let height = usize::from(height as u16).max(1);
        let mut rows = Vec::with_capacity(height);
        let mut blocks = Vec::with_capacity(height);
        let mut hits: Vec<Vec<Hit>> = Vec::with_capacity(height);
        macro_rules! push {
            ($line:expr, $block:expr, $hits:expr) => {{
                rows.push($line);
                blocks.push($block);
                hits.push($hits);
            }};
        }
        if let Some(index) = sticky {
            let line = body
                .get(index)
                .map(|line| (**line).clone())
                .unwrap_or_else(|| Line(Vec::new()));
            push!(line, Block::User, Vec::new());
        }
        // The pinned row takes the viewport's spare row: the rows under it
        // are the viewport's own, from `from` to the newest.
        for (offset, line) in body.iter().skip(from).take(viewport).enumerate() {
            let block = if from + offset < head_len && sticky.is_none() {
                Block::Banner
            } else if line.0.iter().any(|(style, _)| *style == Style::User) {
                Block::User
            } else {
                Block::Reply
            };
            push!((**line).clone(), block, Vec::new());
        }
        let under = height.saturating_sub(pinned_len);
        // A short transcript leaves blank rows between its last row and the
        // pinned block; the canvas writes that gap as part of the frame.
        let gap = under.saturating_sub(rows.len());
        for _ in 0..gap {
            push!(Line(Vec::new()), Block::None, Vec::new());
        }
        for (offset, line) in below.into_iter().enumerate() {
            let block = if offset + 1 == pinned_len && height > 1 {
                Block::Status
            } else {
                Block::Input
            };
            let line_hits = below_hits.get(offset).cloned().unwrap_or_default();
            push!(line, block, line_hits);
        }
        let cursor = (row < pinned_len).then_some((under + row, column.min(width)));
        Frame {
            size: Size {
                width: width as u16,
                height: height as u16,
            },
            rows,
            blocks,
            hits,
            cursor,
            shown: (from, viewport),
            wants,
        }
    }
}

/// Where this view reads the core: the screen's size, how far back the
/// transcript is scrolled, and whether the next draw replaces it. Each view
/// keeps its own.
#[derive(Default)]
pub struct Local {
    /// The list open under the prompt, if any.
    pub pick: Option<Pick>,
    /// The question a costly command waits on, if any.
    pub confirm: Option<Confirm>,
    /// The rows a view opens with, above every row the transcript fold
    /// builds: the banner, and the blank row that sets it apart.
    pub head: Vec<Line>,
    /// `head` broken into screen rows at the width of the last frame.
    pub head_rows: Vec<Line>,
    /// The wrapped body the last frame drew, and where each body row began in
    /// it: a push wraps only what it adds, and a table is boxed as one run.
    pub rows: Vec<Line>,
    pub starts: Vec<usize>,
    /// The id of each body row `starts` covers, as it was when wrapped: a
    /// click resolves to the row the reader saw, whatever moved since.
    pub ids: Vec<u64>,
    /// How many of the core's body rows `rows` covers, at what width, and how
    /// many the window had already dropped when it began.
    pub wrapped: usize,
    pub wrap_width: usize,
    pub wrap_base: u64,
    /// The screen row the newest user message begins at, when the window
    /// still holds it.
    pub user_screen: Option<usize>,
    /// The last key press, which did nothing, and when: a second press of
    /// the same key soon after acts as `twice` entries say.
    pub armed: Option<(Key, Moment)>,
    /// The cell and moment of the last click, for the one that takes a list's
    /// choice: a second click on the same cell, soon after.
    pub clicked: Option<(Moment, usize, usize)>,
    /// The cells a drag holds, when it began on a row no click acts on: what
    /// the frame shows reversed, and what a release copies.
    pub selection: Option<Selection>,
    pub width: usize,
    pub height: usize,
    /// Rows the transcript is scrolled back from its newest one, clamped by
    /// the terminal against the rows it holds.
    pub scroll: usize,
    /// How far `scroll` can go before the newest row fills the screen: the
    /// terminal's own count, kept so a wheel notch cannot pass the oldest row.
    pub scroll_max: usize,
    /// The rows the last frame counted, and the layout it counted them in:
    /// what a scrolled-back reader's offset grows by when rows are added.
    pub seen: (usize, (u64, usize)),
    /// Where the last frame's transcript began and how many rows it drew,
    /// and the row it pinned at its top: a click resolves through them.
    pub shown: (usize, usize),
    pub sticky: Option<usize>,
    /// The next draw replaces the screen: the transcript was replayed after
    /// an edit or a session switch, so rows it dropped must leave the screen.
    pub repaint: bool,
}

impl Local {
    /// Break the rows of the core's window the last frame has not seen yet,
    /// or all of them when the width or the window changed. The banner is
    /// wrapped beside the body: it is the frame's first rows.
    pub fn wrap(&mut self, core: &Core) {
        let width = self.limit();
        if width != self.wrap_width || self.wrap_base != core.body_gen {
            self.head_rows.clear();
            self.starts.clear();
            self.ids.clear();
            self.rows.clear();
            self.wrapped = 0;
            self.user_screen = None;
        }
        if self.wrapped > core.body.len() {
            self.starts.clear();
            self.ids.clear();
            self.rows.clear();
            self.wrapped = 0;
            self.user_screen = None;
        }
        // The banner is a handful of rows: it is wrapped every frame, and a
        // name or a launcher that changes never needs a cache of its own.
        self.head_rows = (self.head.iter())
            .flat_map(|line| line.wrap(width))
            .collect();
        let body = &core.body;
        // A table is boxed as a run, so a run a new row extends is wrapped
        // again from its start.
        let mut from = self.wrapped;
        if from < body.len() && matches!(body[from].kind, RowKind::Table { .. }) {
            while from > 0 && matches!(body[from - 1].kind, RowKind::Table { .. }) {
                from -= 1;
            }
            self.rewind(from);
        }
        while from < body.len() {
            let start = self.rows.len();
            if matches!(body[from].kind, RowKind::Table { .. }) {
                let mut end = from + 1;
                while end < body.len() && matches!(body[end].kind, RowKind::Table { .. }) {
                    end += 1;
                }
                self.rows.extend(grid::table(&body[from..end], width));
                for row in &body[from..end] {
                    self.starts.push(start);
                    self.ids.push(row.id);
                }
                from = end;
                continue;
            }
            self.rows.extend(grid::row(&body[from], width));
            self.starts.push(start);
            self.ids.push(body[from].id);
            from += 1;
        }
        self.wrapped = body.len();
        self.wrap_width = width;
        self.wrap_base = core.body_gen;
        self.user_screen = core
            .user_row
            .and_then(|index| self.starts.get(index))
            .map(|start| start + self.head_rows.len());
    }
    /// Drop the wrapped rows from body row `from` on.
    fn rewind(&mut self, from: usize) {
        if from >= self.starts.len() {
            self.rows.clear();
            self.starts.clear();
            self.ids.clear();
            return;
        }
        self.rows.truncate(self.starts[from]);
        self.starts.truncate(from);
        self.ids.truncate(from);
        self.wrapped = from;
        self.user_screen = None;
    }
    /// The id of the transcript row a click on screen row `row` lands on, as
    /// the last frame drew it: a wrapped row's own body row, never its text.
    /// The banner, the live rows and the pinned block have none.
    pub fn row_id(&self, row: usize) -> Option<u64> {
        let (from, viewport) = self.shown;
        if row >= viewport + usize::from(self.sticky.is_some()) {
            return None;
        }
        // The pinned row is the first of the transcript's, and the rows under
        // it go on from `from`.
        let absolute = match (self.sticky, row) {
            (Some(pinned), 0) => pinned,
            (Some(_), row) => from + row - 1,
            (None, row) => from + row,
        };
        let index = absolute.checked_sub(self.head_rows.len())?;
        if index >= self.rows.len() {
            return None;
        }
        let body = self.starts.partition_point(|start| *start <= index);
        self.ids.get(body.checked_sub(1)?).copied()
    }
    /// The cells a transcript row may fill: one short of the screen, so a
    /// wrap never depends on the last column.
    pub fn limit(&self) -> usize {
        self.width.saturating_sub(1).max(2)
    }
    /// Rows one page of the transcript moves: half the screen.
    pub fn page(&self) -> usize {
        (self.height / 2).max(1)
    }
    /// Whether the next draw replaces the screen, once.
    pub fn take_repaint(&mut self) -> bool {
        std::mem::take(&mut self.repaint)
    }
    /// Ask the next draw to replace the screen, keeping the rows that wait.
    pub fn repaint(&mut self) {
        self.repaint = true;
        self.scroll = 0;
    }
    /// The question a costly command waits on, and the list it closes.
    pub fn confirm(&mut self, question: String, command: Command) {
        self.pick = None;
        self.confirm = Some(Confirm { question, command });
    }
    /// A key answered while a question waits: yes runs the command, anything
    /// else closes the question.
    pub fn confirm_key(&mut self, key: Key) -> Action {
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
    /// The cells a drag held, once the button is let go of. A click that
    /// never moved holds nothing: it focuses or places, and copies nothing.
    pub fn released(&mut self) -> Option<Selection> {
        self.selection
            .take()
            .filter(|selection| selection.start != selection.end)
    }
    /// A prompt waiting for the turn's next pause: the `»` of the input's
    /// frame in the accent, its place in the queue when several wait, and its
    /// own first line as the prompt's.
    pub fn waiting(&self, number: Option<&str>, text: &str) -> Line {
        let number = number.and_then(|number| number.trim_end_matches(". ").parse().ok());
        waiting(number, text)
    }
    /// Move back `rows`, no further than the oldest row the viewport keeps.
    pub fn back(&mut self, rows: usize) {
        self.scroll = self.scroll.saturating_add(rows).min(self.scroll_max);
    }
    /// Move forward `rows`, no further than the newest row.
    pub fn forward(&mut self, rows: usize) {
        self.scroll = self.scroll.saturating_sub(rows);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warm() -> lh_core::record::Warm {
        lh_core::record::Warm {
            at_ms: 20,
            phase: warming::Phase::Idle,
            source: 10,
            exchange: lh_core::record::Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(
                    lh_core::usage::Usage::parse(&serde_json::json!({
                        "prompt_tokens": 100_000,
                        "completion_tokens": 1,
                        "prompt_tokens_details": {"cached_tokens": 100_000},
                        "cost": 0.25,
                    }))
                    .unwrap(),
                ),
                cost_usd_estimate: Some(0.5),
                body_sha256: "0123456789abcdef".into(),
                ..lh_core::record::Attempt::default()
            },
        }
    }

    #[test]
    fn warming_is_billed_once_without_changing_inference_or_live_output() {
        let mut core = Core::default();
        core.meta.cost = true;
        core.usage.add(
            Some(
                lh_core::usage::Usage::parse(&serde_json::json!({
                    "prompt_tokens": 100, "completion_tokens": 3, "cost": 0.5,
                }))
                .unwrap(),
            ),
            None,
        );
        core.usage.decode = Rate {
            tokens: 3,
            ms: 1_000,
            measured: false,
        };
        core.turn = core.usage.clone();
        core.children.cost_usd = 0.5;
        core.children.priced = true;
        core.activity = Some("working");
        core.model_activity = Some(ModelActivity::Generating);
        core.unsent = 4;
        core.stream(Style::Plain, "still generating");
        let inference = core.usage.clone();
        let turn = core.turn.clone();
        let rows = core.body.len();
        core.update(Event::Record(Record::Warm(warm())), Moment::from_millis(20));
        assert_eq!(core.usage, inference);
        assert_eq!(core.turn, turn);
        assert_eq!(core.model_activity, Some(ModelActivity::Generating));
        assert_eq!(core.activity, Some("working"));
        assert_eq!(core.unsent, 4);
        assert_eq!(core.streamed_text, "still generating");
        assert_eq!(core.body.len(), rows);
        assert_eq!(core.warm_requests, 1);
        assert_eq!(core.warming_usage.cost_usd, 0.25, "actual beats estimate");
        let status = core.status(200, false).text();
        assert!(status.contains("103 ctx"), "{status}");
        assert!(status.contains("$1.25"), "{status}");
        let mut failed = warm();
        failed.exchange.error = Some("IncompleteResponse".into());
        failed.exchange.usage = None;
        failed.exchange.cost_usd_estimate = None;
        core.record_event(Record::Warm(failed), Moment::from_millis(30));
        assert!(core.warming_usage.unpriced);
        assert!(core.status(200, false).text().contains("≥ $1.25"));
        assert_eq!(core.usage, inference);
    }

    #[test]
    fn replay_restores_whole_history_warming_instead_of_adding_the_tail() {
        let mut total = UsageTotal::default();
        warm().count(&mut total);
        warm().count(&mut total);
        let tail = [Record::Warm(warm())];
        let inference = UsageTotal::default();
        let replay = Replay {
            messages: &[],
            tail: &tail,
            skipped: 2,
            usage: &inference,
            warming: &total,
            warm_requests: 2,
            open: false,
        };
        let mut core = Core::default();
        let mut local = Local::default();
        for _ in 0..2 {
            core.replay(
                &mut local,
                &replay,
                Moment::default(),
                None,
                &Program::default(),
            );
            assert_eq!(core.warming_usage, total);
            assert_eq!(core.warm_requests, 2);
            assert_eq!(core.usage, inference);
        }
        core.select(&mut local, Moment::default());
        assert_eq!(core.warm_requests, 0);
        assert_eq!(core.warming_usage, UsageTotal::default());
        assert_eq!(core.warming, warming::Status::default());
    }

    #[test]
    fn cache_diagnostic_keeps_unknown_prices_explicit_and_uses_the_given_clock() {
        let status = warming::Status {
            state: warming::State::Scheduled,
            reason: None,
            next_at_ms: Some(2_001),
            decision: None,
        };
        let text = cache_diagnostic(&status, &UsageTotal::default(), 0, 1_000);
        assert!(text.contains("due in 2s"), "{text}");
        assert!(text.contains("warming requests: 0"), "{text}");
        assert!(text.contains("cost unknown"), "{text}");
    }

    #[test]
    fn a_core_numbers_its_rows_and_keeps_its_spacing() {
        let mut core = Core::default();
        core.row(Line::new(Style::Plain, "one"));
        core.row(Line::new(Style::Plain, "two"));
        let ids: Vec<u64> = core.body.iter().map(|row| row.id).collect();
        assert_eq!(ids, [0, 1]);
        assert_eq!(core.window_first, 0);
        assert_eq!(core.body[0].kind, RowKind::Paragraph);
        // A change of spacing sets one block off from the next.
        core.block_row(
            Spacing::User,
            RowKind::User,
            Line::raw(Style::User, "mine".into()),
        );
        // `row` leaves no spacing behind it, so the next block opens at once.
        let texts: Vec<String> = core.body.iter().map(Row::text).collect();
        assert_eq!(texts, ["one", "two", "mine"]);
        // Two blocks of unlike spacing are set apart.
        core.block_row(
            Spacing::Text,
            RowKind::Paragraph,
            Line::new(Style::Plain, "ours"),
        );
        let texts: Vec<String> = core.body.iter().map(Row::text).collect();
        assert_eq!(texts, ["one", "two", "mine", "", "ours"]);
    }

    #[test]
    fn a_full_window_says_once_at_its_top_how_many_rows_left() {
        let mut core = Core {
            window: 1024,
            ..Core::default()
        };
        for n in 0..200 {
            core.row(Line::raw(
                Style::Plain,
                format!("{n:03} {}", "x".repeat(46)),
            ));
        }
        assert!(core.dropped > 0, "the budget pushed rows out");
        assert!(core.body_bytes <= 1024, "the window stayed bounded");
        assert_eq!(
            core.window_first,
            core.body.first().unwrap().id,
            "the window starts at what it holds"
        );
        let notes = (core.body.iter())
            .filter(|row| row.text().ends_with("left this view"))
            .count();
        assert_eq!(notes, 0, "no row of the window says it");
        let note = core.earlier().expect("one note at the window's top").text();
        assert_eq!(
            note,
            format!("{} earlier rows left this view", core.dropped)
        );
        assert!(
            !core.body.iter().any(|row| row.text().starts_with("000 ")),
            "the oldest row left"
        );
    }

    #[test]
    fn read_back_rows_take_ids_below_the_window_and_join_with_one_blank() {
        let mut core = Core::default();
        core.row(Line::raw(Style::Plain, "new".into()));
        let view = core.window_first;
        assert_eq!(view, 0);
        let older: Vec<Row> = ["a0", ""]
            .iter()
            .map(|text| {
                Row::new(
                    0,
                    RowKind::Paragraph,
                    Line::raw(Style::Plain, (*text).into()),
                )
            })
            .collect();
        core.prepend(older, 20);
        let texts: Vec<String> = core.body.iter().map(Row::text).collect();
        assert_eq!(texts, ["a0", "", "new"], "one blank row joins the chunks");
        assert_eq!(
            core.window_first, view,
            "the window still starts where it did"
        );
        assert_eq!(core.body.len(), 3, "the head holds the read-back rows");
        assert_eq!(core.window().len(), 1, "the window holds only its own row");
        assert_eq!(core.window()[0].text(), "new");
        assert_eq!(core.start(), 20);
        core.retract(12);
        assert_eq!(core.start(), 12);
        core.done();
        assert!(core.exhausted);
    }

    #[test]
    fn a_live_row_wraps_where_the_body_does() {
        let mut core = Core::default();
        core.stream(
            Style::Plain,
            "the quick brown fox jumps over the lazy dog and keeps going",
        );
        let program = Program {
            name: "lh",
            title: "",
            version: "",
        };
        let mut local = Local {
            width: 20,
            height: 12,
            ..Local::default()
        };
        let limit = local.limit();
        let frame = core.frame(&mut local, Moment::default(), &program);
        let live: Vec<String> = (frame.rows.iter())
            .map(Line::text)
            .filter(|text| text.contains(' ') || text.contains("going"))
            .collect();
        assert!(live.len() > 1, "the live text wraps: {live:?}");
        for text in &live {
            assert!(
                crate::width::columns(text) <= limit,
                "{text:?} is wider than the body's {limit}"
            );
        }
    }

    #[test]
    fn a_click_resolves_to_the_body_row_the_frame_drew() {
        // Two banner rows, then body rows 10, 11 (two screen rows) and 12,
        // and one live row under them.
        let blank = || Line(Vec::new());
        let mut local = Local {
            head_rows: vec![blank(); 2],
            rows: vec![blank(); 4],
            starts: vec![0, 1, 3],
            ids: vec![10, 11, 12],
            shown: (2, 6),
            ..Local::default()
        };
        assert_eq!(local.row_id(0), Some(10), "the first transcript row");
        assert_eq!(local.row_id(1), Some(11));
        assert_eq!(local.row_id(2), Some(11), "a wrapped row is its body row's");
        assert_eq!(local.row_id(3), Some(12));
        assert_eq!(local.row_id(4), None, "a live row has no id");
        assert_eq!(local.row_id(6), None, "nothing is drawn there");
        // A pinned row is the transcript's own, drawn above the rest.
        local.shown = (1, 5);
        local.sticky = Some(4);
        assert_eq!(local.row_id(0), Some(11), "the pinned row");
        assert_eq!(local.row_id(1), None, "the banner's second row");
        assert_eq!(local.row_id(2), Some(10), "and then the transcript");
        assert_eq!(local.row_id(6), None, "past the rows drawn");
    }

    #[test]
    fn a_queue_holds_prompts_until_the_turn_takes_them() {
        let mut core = Core::default();
        core.queued("first");
        core.queued("second");
        assert_eq!(core.pending, ["first", "second"]);
        core.pending(vec!["third".into()]);
        assert_eq!(core.pending, ["third"]);
    }

    fn program() -> Program {
        Program {
            name: "lh",
            title: "",
            version: "",
        }
    }

    #[test]
    fn a_pinned_user_row_leaves_the_newest_row_on_screen() {
        let mut core = Core::default();
        core.user("mine");
        for n in 0..30 {
            core.row(Line::raw(Style::Plain, format!("row {n}")));
        }
        let mut local = Local {
            width: 40,
            height: 12,
            ..Local::default()
        };
        let frame = core.frame(&mut local, Moment::default(), &program());
        let texts: Vec<String> = frame.rows.iter().map(Line::text).collect();
        assert!(local.sticky.is_some(), "the user row is pinned: {texts:?}");
        assert_eq!(texts[0], "mine");
        assert!(texts.iter().any(|text| text == "row 29"), "{texts:?}");
    }

    #[test]
    fn scrolled_back_rows_stay_put_while_rows_are_added() {
        let mut core = Core::default();
        for n in 0..30 {
            core.row(Line::raw(Style::Plain, format!("row {n}")));
        }
        let mut local = Local {
            width: 40,
            height: 12,
            scroll: 6,
            ..Local::default()
        };
        let first = core.frame(&mut local, Moment::default(), &program());
        for n in 30..35 {
            core.row(Line::raw(Style::Plain, format!("row {n}")));
        }
        let second = core.frame(&mut local, Moment::default(), &program());
        assert_eq!(second.shown.0, first.shown.0, "the rows read stay put");
        assert_eq!(second.rows[0].text(), first.rows[0].text());
        assert_eq!(local.scroll, 11);
    }

    #[test]
    fn a_narrow_rule_is_as_wide_as_the_screen() {
        let core = Core::default();
        for width in 1..12 {
            let rule = core.bottom_rule_counted(width, 5, false).text();
            assert_eq!(crate::width::columns(&rule), width, "{rule:?}");
        }
    }

    #[test]
    fn a_narrow_status_line_keeps_auto() {
        let mut core = Core::default();
        // The profile's words do not fit beside it: they go, and it stays.
        core.meta.head = "provider/a-long-model-name high".into();
        core.meta.auto = true;
        let status = core.status(30, false).text();
        assert!(status.contains("auto"), "{status:?}");
    }

    #[test]
    fn a_cut_off_reply_is_completed_from_its_record_across_lines() {
        let mut core = Core::default();
        core.update(
            Event::Text {
                content: "a\nb".into(),
            },
            Moment::default(),
        );
        let record = Message::text(Role::Assistant, "a\nb\nc".into());
        core.message(&record, Moment::default());
        let texts: Vec<String> = core.body.iter().map(Row::text).collect();
        assert_eq!(texts, ["a", "b", "c"]);
    }

    #[test]
    fn a_click_without_a_drag_selects_nothing() {
        let mut local = Local::default();
        let at = |column, code| Mouse {
            code,
            column,
            row: 3,
        };
        local.hold(&at(4, lh_core::keys::Code::Click));
        assert!(local.released().is_none(), "a click copies nothing");
        local.hold(&at(4, lh_core::keys::Code::Click));
        local.drag(&at(9, lh_core::keys::Code::Drag));
        assert!(local.released().is_some(), "a drag still copies");
    }

    #[test]
    fn a_click_answers_from_the_row_it_lands_on() {
        let pinned = Pinned {
            rows: vec![Line::new(Style::Plain, "status")],
            row: 0,
            column: 0,
            hits: vec![vec![Hit {
                start: 0,
                end: 3,
                click: Click::Latest,
            }]],
        };
        // One pinned row on a five-row screen is its last row.
        assert_eq!(pinned.hit(1, 4, 5), Some(Click::Latest));
        assert_eq!(pinned.hit(3, 4, 5), None, "past the span");
        assert_eq!(pinned.hit(1, 0, 5), None, "above the pinned rows");
        assert_eq!(pinned.hit(1, 9, 5), None, "below the screen");
    }

    #[test]
    fn a_reader_moves_no_further_than_the_transcript_holds() {
        let mut local = Local {
            scroll_max: 5,
            ..Local::default()
        };
        local.back(3);
        assert_eq!(local.scroll, 3);
        local.back(3);
        assert_eq!(local.scroll, 5, "the oldest row is the end of the way back");
        local.forward(2);
        assert_eq!(local.scroll, 3);
        local.forward(9);
        assert_eq!(
            local.scroll, 0,
            "the newest row is the end of the way forward"
        );
    }

    #[test]
    fn a_compaction_is_the_activity_while_it_runs() {
        let mut core = Core::default();
        assert_eq!(core.working(), "working");
        core.compacting = true;
        assert_eq!(core.working(), "compacting");
        core.notification = "\u{7}".into();
        assert_eq!(core.take_notification(), "\u{7}");
        assert_eq!(core.take_notification(), "");
    }
}
