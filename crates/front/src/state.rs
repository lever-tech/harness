//! The front end's state, split by whose it is: `Core` is the session as a
//! value, which a terminal and a page hold the same, and `Local` is the screen
//! this view reads it on and how far back it has scrolled.

use crate::{
    grid,
    grid::Size,
    input::Mouse,
    line::{
        CallStatus, Line, Origin, Row, RowKind, Spacing, Style, Tool as CallTool, clip, layout,
        layout_range, plural, safe, safe_borrowed, tokens,
    },
    markdown::Blocks,
    pick::{Kind, Pick},
    prompt::{INPUT_LIMIT, Prompt, clean},
    text_replay::{self, Key as TextKey, TextReplay, TextRow},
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
use std::ops::Range;
use std::time::Duration;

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
pub const WINDOW_BYTES: usize = 4 * 1024 * 1024;
/// Empty and tiny rows still consume metadata and wrap-cache entries.
const WINDOW_ROWS: usize = 8192;
const WINDOW_METADATA: usize = 4 * 1024 * 1024;
/// Logical rows per call block. Details live only in the row window; a closed
/// header keeps source coordinates, never a second copy of its commands.
const BLOCK: usize = 256;
/// The tree a block draws: its header stands one column in, and each item
/// hangs off the header's arrow, the last with a corner. The grid carries the
/// stem down an item's wrapped rows.
const BRANCH: &str = " ├ ";
const LAST: &str = " └ ";
/// The id of the header a folded block shows while its calls run: it stands
/// in the live rows, where its time grows, until the block's last call
/// lands. JavaScript reads it whole, so it is no wider than 53 bits.
pub const LIVE_HEADER: u64 = (1 << 53) - 1;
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Program {
    pub name: std::borrow::Cow<'static, str>,
    pub title: std::borrow::Cow<'static, str>,
    pub version: std::borrow::Cow<'static, str>,
}

/// An authority target with escaped display text, layout and input guard.
/// Closing the display neither answers nor cancels accepted work.
#[derive(Clone, Debug)]
pub struct Ask {
    pub question: Question,
    pub answering: bool,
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
pub fn answers(row: &Line, id: Option<u64>, keys: &Bindings) -> Vec<Hit> {
    let labels: Vec<_> = if id.is_some() {
        [Bound::ApprovalAllow, Bound::ApprovalDeny]
            .into_iter()
            // A multi-action chain describes routing, not a single clickable
            // choice. Simple hints retain exact semantic approval hit targets.
            .filter(|bound| {
                keys.entries()
                    .any(|(_, entries)| entries.len() == 1 && entries[0].bound == *bound)
            })
            .map(|bound| (safe(&keys.hint(bound)), bound == Bound::ApprovalAllow))
            .collect()
    } else {
        // Local cost confirmation has its own fixed grammar, not approval keys.
        vec![("y goes ahead".into(), true), ("n or esc".into(), false)]
    };
    labels
        .into_iter()
        .filter_map(|(text, yes)| {
            span(row, &text).map(|(start, end)| Hit {
                start,
                end,
                click: Click::Answer(yes, id),
            })
        })
        .collect()
}

/// The session as any view shows it: the transcript it prints, the turn it
/// runs, what that turn spent, and what its status line says. No path, no
/// clock and no terminal is in it.
#[derive(Default)]
pub struct Core {
    pub status: Option<lh_core::status::Status>,
    status_at: Moment,
    pub meta: Meta,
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
    pub keys: Bindings,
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
    /// Originating-view admission identities, in the same order as pending.
    /// Native Worker supplies its already-reconciled strings instead.
    pub(crate) pending_admissions: Vec<(lh_core::authority::Receipt, u64)>,
    /// Public receipt count only; other views' accepted bodies stay private.
    pub queued_count: Option<usize>,
    /// The block of calls since the last row the user can read, while it is
    /// open: what a row arriving now folds into one row.
    group: Option<Group>,
    /// The blocks the reader opened, by the key of the call they began with.
    opened: BTreeSet<String>,
    /// The blocks that folded, by their key.
    groups: BTreeMap<String, Details>,
    /// The block each header row folds or opens, by the header's row id: a
    /// click on the row turns it over. A row is never found by its text.
    folds: BTreeMap<u64, String>,
    /// The transcript this view keeps, oldest first, with no width in it.
    pub body: crate::rows::Rows,
    /// The bytes `body` holds, so trimming it is not a scan.
    pub body_bytes: usize,
    body_metadata: usize,
    /// Captured owner display interval covering the materialized transcript.
    /// Its revision fences readback; physical suffixes are never an edit seam.
    pub display: Option<([u64; 2], u64, u64)>,
    /// The newer edge was evicted during older movement. Live/admission state
    /// keeps progressing, but only an owner replay may restore that missing edge.
    pub detached: bool,
    source: Option<Origin>,
    live_source: Option<lh_core::projection::LiveSource>,
    live_spacing: Option<Spacing>,
    preview_rows: usize,
    before: Option<Origin>,
    before_header: bool,
    before_scan: Option<BeforeScan>,
    /// One moved decoder source, indexed only for explicit canonical paging.
    text_replay: Option<TextReplay>,
    /// Actual checkpoint capacity, or the reservation while callbacks run.
    text_metadata: usize,
    text_target: Option<Origin>,
    link_query: Option<(u64, Option<usize>, usize)>,
    pub(crate) link_reply: Option<String>,
    next_display: u64,
    context: u64,
    after: Option<(u64, u64, u64)>,
    retain_older: bool,
    /// Once a forward staging prefix fills, later smaller pieces must not
    /// sneak past its first evicted piece and leave a hole in the interval.
    refill_full: bool,
    detail: Option<Detail>,
    detail_serial: u64,
    /// On a refill canvas, the block it rebuilds: once that block closes,
    /// the canvas is sealed, and what the same record shows after it, a
    /// turn's end, is not the block's.
    refill: Option<String>,
    sealed: bool,
    next_row: u64,
    /// The smallest id the window holds: a page drops every row below it.
    pub window_first: u64,
    /// The log offset the oldest row kept began at.
    first_start: u64,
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
    live_stream: bool,
    stream_bytes: usize,
    stream_rows: u64,
    recording: bool,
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
    pub compacting: bool,
    /// Replies whose thinking the last request left out.
    pub unsent: usize,
    /// Bytes for the terminal itself, written before the next frame.
    pub notification: String,
    /// One pending host-neutral attention request, coalesced with terminal bytes.
    notice: Option<String>,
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
    /// Explicit latest, distinct from stepping into the next missing interval.
    Latest,
    /// Replace the `$` word from this start to the cursor with the snippet
    /// that word names, in at most this many bytes.
    Snippet(usize, String, usize),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub click: Click,
}

pub struct Pinned {
    pub rows: Vec<Line>,
    pub row: usize,
    pub column: usize,
    /// One entry per row of `rows`, in the same order.
    pub hits: Vec<Vec<Hit>>,
    /// The complete generated question panel survived viewport clipping.
    pub approval: bool,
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

#[derive(Clone, Debug, serde::Serialize)]
pub struct Token {
    pub text: String,
    pub style: Style,
    pub action: Option<crate::Act>,
    pub rank: u8,
}

/// Native viewport rows and readback facts. Click geometry stays in Local;
/// grid::Frame is the renderer's projection, not a second portable scene.
pub struct Frame {
    pub size: Size,
    pub rows: Vec<Line>,
    pub cursor: Option<(usize, usize)>,
    pub shown: (usize, usize),
    pub wants: bool,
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
    pub command: String,
    /// What it loads as stdin, and the name its output is stored as.
    pub load: Option<String>,
    pub store: Option<String>,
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
impl Call {
    /// A shell call `id` asked for at `since`, before its arguments are read.
    fn unread(id: String, since: Moment) -> Self {
        Self {
            id,
            command: "?".into(),
            load: None,
            store: None,
            view: false,
            tool: "shell",
            since,
            why: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    /// The child's session id, as `/session` names it.
    pub id: String,
    /// Its name within the session, its id's last part.
    pub name: String,
    pub busy: bool,
    /// What it is doing now, in the phases a turn's rule names.
    pub activity: Option<&'static str>,
    /// When the turn it runs began, on this view's clock: converted from the
    /// child's record, which times it on the wall clock.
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
    /// The calls answered, and those announced but not yet answered: the
    /// tail shows the running ones under the header.
    calls: usize,
    running: usize,
    /// The rows the block printed, as they were printed.
    rows: usize,
    origin: Option<Origin>,
    context: u64,
    through: u64,
    /// The first body index the block occupies.
    start: usize,
    /// What the calls took, as their results timed them.
    elapsed: Duration,
    /// How often the model reasoned in the block, for how long, and the
    /// tokens it spent.
    thoughts: usize,
    thinking: Duration,
    thought: u64,
    /// A call failed, an exit code or an edit the user cannot see folded away.
    attention: bool,
}

/// A block's header row: a call row, marked when a call in it failed.
fn header_kind(group: &Group) -> RowKind {
    RowKind::Call {
        tool: CallTool::Shell,
        status: match group.attention {
            true => CallStatus::Attention,
            false => CallStatus::Done,
        },
        artifact: None,
    }
}

/// An item of a block: it hangs off the tree, a corner when it is the last.
fn branch(line: Line, last: bool) -> Line {
    let glyph = if last { LAST } else { BRANCH };
    let mut out = Line::raw(Style::Secondary, glyph.into());
    out.0.extend(line.0);
    out
}

/// `4s · 1.2k tokens`: what reasoning took.
fn thinking(took: Duration, thought: u64) -> String {
    let mut text = duration(took, false);
    if thought > 0 {
        text.push_str(&format!(" · {} tokens", tokens(thought)));
    }
    text
}

/// What a block of calls is keyed by: its first call, its count and the last
/// thing it ran, so two blocks are one only when they read the same.
fn group_key(group: &Group) -> String {
    group.first.clone()
}

/// Closed interaction metadata. The materialized header and expanded rows are
/// charged once, in the body. Reopening rereads the captured owner's sources.
#[derive(Clone)]
struct Details {
    origin: Option<Origin>,
    context: u64,
    through: u64,
}

/// One correlated, revision-fenced group refill, shared by native and portable
/// adapters. Hosts fetch only Record fragments, never render their own details.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detail {
    pub revision: [u64; 2],
    pub first: u64,
    pub records: u64,
    id: u64,
    key: String,
    origin: Origin,
    opened: bool,
    serial: u64,
}

/// A completed preceding interval can contain no rows. Its frontier belongs
/// to the unchanged visible seam, not to a newly retained prefix of a record.
#[derive(Clone, Copy)]
struct BeforeScan {
    revision: [u64; 2],
    origin: Origin,
    first: u64,
}

impl Core {
    pub fn queued_len(&self) -> usize {
        self.queued_count.unwrap_or(0).max(self.pending.len())
    }
    /// A session's portable facts and the row budget its host provides.
    /// Zero selects the native default, just as it does for `Default`.
    pub fn new(meta: Meta, window: usize) -> Self {
        Self {
            meta,
            window,
            ..Self::default()
        }
    }
    /// A checked prepared transcript replaces an old one only after complete
    /// materialization. Carry generations and hit ids across that replacement:
    /// an old frame's click must never name a new row with the same local id.
    pub fn rebase(&mut self, previous: &Core) {
        self.next_row = previous.next_row;
        let mut targets = BTreeMap::new();
        for row in &mut self.body {
            let id = self.next_row;
            self.next_row = self.next_row.wrapping_add(1);
            if let Some(target) = self.folds.remove(&row.id) {
                targets.insert(id, target);
            }
            row.id = id;
        }
        self.folds = targets;
        self.window_first = self.body.first().map_or(self.next_row, |row| row.id);
        self.generation = previous.generation.wrapping_add(1);
        self.body_gen = previous.body_gen.wrapping_add(1);
        self.live_gen = previous.live_gen.wrapping_add(1);
    }
    /// The bell and notification to write before the next frame, once.
    pub fn take_notification(&mut self) -> String {
        self.notice = None;
        std::mem::take(&mut self.notification)
    }
    pub(crate) fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }
    /// A prompt sent while the turn runs: it waits above the prompt until
    /// the turn takes it at its next pause.
    pub fn queued(&mut self, text: &str) {
        self.live_gen = self.live_gen.wrapping_add(1);
        self.pending.push(text.into());
    }
    /// Replace queue presentation with the authority's disposition. Draft and
    /// returned-input history are independent and must not be cleared here.
    pub fn pending(&mut self, texts: Vec<String>) {
        if self.pending != texts {
            self.live_gen = self.live_gen.wrapping_add(1);
        }
        self.pending = texts;
        self.pending_admissions.clear();
    }
    /// Move the effect's sole retained body into queue presentation. Completion
    /// order is not admission order; duplicate text is deliberately irrelevant.
    pub(crate) fn admitted(
        &mut self,
        text: String,
        receipt: lh_core::authority::Receipt,
        end: u64,
    ) {
        let at = self
            .pending_admissions
            .partition_point(|(known, _)| known.input < receipt.input);
        self.pending.insert(at, text);
        self.pending_admissions.insert(at, (receipt, end));
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// Worker::pending's identity retention rule, fenced by the actual accepted
    /// log end rather than a command ID sampled by another reader.
    pub(crate) fn reconcile_pending(
        &mut self,
        receipts: &[lh_core::authority::Receipt],
        through: u64,
    ) {
        for at in (0..self.pending_admissions.len()).rev() {
            let (receipt, end) = &self.pending_admissions[at];
            if *end <= through && !receipts.contains(receipt) {
                self.pending_admissions.remove(at);
                self.pending.remove(at);
                self.live_gen = self.live_gen.wrapping_add(1);
            }
        }
    }
    fn retire_pending(&mut self, receipt: &lh_core::authority::Receipt) {
        if let Some(at) = self
            .pending_admissions
            .iter()
            .position(|(known, _)| known == receipt)
        {
            self.pending_admissions.remove(at);
            self.pending.remove(at);
            self.live_gen = self.live_gen.wrapping_add(1);
        }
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
    /// One logical line: prefix, tool label, command, and metadata. Scrollback wrapping belongs to the terminal, not the log.
    pub fn call(&self, call: &Call, note: Option<Line>, prefix: &str) -> Line {
        let mut text = match call.tool {
            "shell" => String::new(),
            tool => format!("{tool} "),
        };
        // A command shows its first line, with an ellipsis for more.
        text.push_str(call.command.lines().next().unwrap_or(""));
        if call.command.contains('\n') {
            text.push_str(" …");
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
    /// No turn runs here any more: nothing times it, and neither a phase nor
    /// the model's own word stays on screen.
    pub fn end_turn(&mut self) {
        self.status = None;
        self.activity = None;
        self.model_stopped();
        self.since = None;
        self.following = false;
    }
    /// No turn of another view runs here any more: the `Started` this view
    /// saw left no `Done`, and `busy` says nothing holds the log.
    pub fn unfollowed(&mut self) {
        if self.following {
            self.end_turn();
        }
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
    /// `? command`, its details, and the rule that asks, each wrapped to `width` and kept off
    /// the left edge, so a long call reads as a block.
    pub fn request(&self, ask: &Ask, width: usize) -> Vec<Line> {
        let (command, _, _) = layout(&ask.question.call, "? ", "  ", width, 0);
        let mut rows: Vec<Line> = (command.into_iter().enumerate())
            .map(|(index, text)| match index {
                0 => Line::raw(Style::Accent, "? ".into()).and(Style::Plain, text[2..].into()),
                _ => Line::raw(Style::Plain, text),
            })
            .collect();
        rows.extend(
            [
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
        let mut rows = self.request(ask, width);
        let keys = [Bound::ApprovalAllow, Bound::ApprovalDeny, Bound::TurnCancel];
        rows.push(
            Line::parts(keys.map(|bound| (Style::Accent, safe(&self.keys.hint(bound)))))
                .clip(width),
        );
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
        if let Some(status) = &self.status {
            return Some(status.phase.label());
        }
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
        let marker = Line::raw(Style::Secondary, more)
            .and(Style::Accent, safe(&self.keys.hint(Bound::ApprovalView)));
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
    pub fn approval_text(&self) -> String {
        let lines: Vec<String> = self.approval_lines().iter().map(Line::text).collect();
        lines.join("\n")
    }
    /// The router has checked the exact last presented target before entering.
    pub(crate) fn answer_bound(&mut self, bound: Bound) -> Action {
        let Some(ask) = self.asking.front_mut() else {
            return Action::None;
        };
        match bound {
            Bound::ApprovalView => Action::Page(self.approval_text()),
            Bound::ApprovalAllow | Bound::ApprovalDeny if !ask.answering => {
                ask.answering = true;
                Action::Answer {
                    run: ask.question.run,
                    id: ask.question.id,
                    choice: if bound == Bound::ApprovalAllow {
                        Approval::AllowOnce
                    } else {
                        Approval::Deny
                    },
                }
            }
            _ => Action::None,
        }
    }
    /// Logical text, never a screen scrape: piece seams introduce no newline.
    pub fn transcript(&self) -> String {
        let mut text = String::new();
        let mut first = true;
        for row in self.window() {
            if !first && row.part.start == 0 {
                text.push('\n');
            }
            first = false;
            text.push_str(&row.text());
        }
        text
    }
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
        self.body_metadata = 0;
        self.display = None;
        self.detached = false;
        self.source = None;
        self.live_source = None;
        self.live_spacing = None;
        self.preview_rows = 0;
        self.before = None;
        self.before_header = false;
        self.before_scan = None;
        self.release_text_replay();
        self.text_target = None;
        self.next_display = 0;
        self.context = 0;
        self.after = None;
        self.retain_older = false;
        self.refill_full = false;
        self.detail = None;
        self.window_first = self.next_row;
        self.first_start = 0;
        self.exhausted = false;
        self.dropped = 0;
        self.user_row = None;
        self.printed = false;
        self.last = None;
        self.stream.clear();
        self.live_stream = false;
        self.stream_bytes = 0;
        self.stream_rows = 0;
        self.recording = false;
        self.stream_style = Style::Plain;
        self.blocks = Blocks::default();
        self.begun = false;
        self.blank = false;
        self.streamed = false;
        self.group = None;
        self.opened.clear();
        self.groups.clear();
        self.folds.clear();
        self.refill = None;
        self.sealed = false;
        self.generation = self.generation.wrapping_add(1);
        self.body_gen = self.body_gen.wrapping_add(1);
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// Resolves a source-referenced destination with the same logical-row parser.
    /// The host supplies a revision/source-fenced owner record, never a log scan.
    #[cfg(test)]
    pub fn resolve_link(
        record: Record,
        row: u64,
        cell: Option<usize>,
        ordinal: usize,
    ) -> Option<String> {
        Self::resolve_display_link(
            lh_core::wire::Recorded::from_record(&record)?,
            row,
            cell,
            ordinal,
        )
    }
    pub fn resolve_display_link(
        record: lh_core::wire::Recorded,
        row: u64,
        cell: Option<usize>,
        ordinal: usize,
    ) -> Option<String> {
        let mut core = Self {
            source: Some(Origin {
                index: 0,
                row: 0,
                part: 0,
                source: Default::default(),
            }),
            link_query: Some((row, cell, ordinal)),
            ..Default::default()
        };
        core.display_record(record, Moment::default());
        core.link_reply
    }
    /// The one contiguous transcript window, shared by terminal and page.
    pub fn window(&self) -> &[Row] {
        &self.body
    }
    /// What `body_bytes` may reach before the oldest rows leave: the page's
    /// own window, or the native one.
    pub fn budget(&self) -> usize {
        match self.window {
            0 => WINDOW_BYTES,
            bytes => bytes.clamp(4, WINDOW_BYTES),
        }
    }
    /// Actual row/vector metadata, including unused and retired vector slots.
    /// Interaction metadata is source-only and separately bounded by row count.
    pub fn row_metadata_bytes(&self) -> usize {
        self.body_metadata + self.body.unused_bytes() + self.text_metadata
    }
    /// The owner must answer Before/After before this call. Its descriptor
    /// revalidates the edit revision, and the exact visible seam includes the
    /// source. A hit moves the sole source and index into a staged page without
    /// record reads, and a miss keeps ordinary semantic-context replay in the
    /// adapter.
    pub(crate) fn canonical_page(
        &mut self,
        head: &lh_core::Head,
        origin: Origin,
        newer: bool,
    ) -> Result<Option<Core>> {
        let seam = self.seam(newer);
        if self.display.map(|at| at.0) != Some(head.revision)
            || seam != Some(origin)
            || (newer && (head.first > origin.index || head.records <= origin.index))
            || (!newer && head.records != self.before_index(origin))
        {
            self.release_text_replay();
            return Err(Error::new("ProjectionHead"));
        }
        if head.first > origin.index || head.records <= origin.index {
            self.release_text_replay();
            return Ok(None);
        }
        let key = TextKey {
            revision: head.revision,
            index: origin.index,
            source: origin.source,
        };
        let Some(replay) = self.text_replay.as_ref() else {
            return Ok(None);
        };
        if replay.key() != key {
            self.release_text_replay();
            return Ok(None);
        }
        if self
            .body
            .iter()
            .any(|row| row.origin == Some(origin) && self.is_header(row.id))
        {
            return Ok(None);
        }
        // The resident row count estimates a useful page without reparsing a
        // fixed 8192-row prefix for every tiny byte window. Dense windows still
        // use their full row allowance, not one checkpoint per page.
        let rows = self.body.len().clamp(256, WINDOW_ROWS) as u64;
        let range = if newer {
            origin.row..origin.row.saturating_add(rows).min(replay.rows())
        } else {
            let end = origin.row.saturating_add(u64::from(origin.part != 0));
            end.saturating_sub(rows)..end
        };
        if range.is_empty() || range.start > range.end || range.end > replay.rows() {
            return Ok(None);
        }
        let replay = self.text_replay.take().expect("checked text replay");
        self.text_metadata = 0;
        let mut core = self.page_canvas();
        core.display = self.display;
        core.opened = self.opened.clone();
        core.text_metadata = replay.metadata_bytes();
        core.stream_style = Style::Plain;
        core.last = if range.start == 0 {
            replay.entrance
        } else {
            Some(Spacing::Text)
        };
        if newer {
            core.after = Some(origin.position());
            core.retain_older = true;
        } else {
            core.seed_before(origin);
        }
        replay.visit(key, range, |row| core.replay_text_row(row))?;
        core.source = None;
        core.text_replay = Some(replay);
        // No seed_end: these rows do not prove a complete owner interval.
        Ok(Some(core))
    }
    /// A forward context fold already has a complete indexed source, but its
    /// bounded rows stop inside that source. Adopt now, without decoding a
    /// second source or claiming the descriptor's unvisited suffix as complete.
    pub fn partial_text_page(&self) -> bool {
        self.after.is_some()
            && self.refill_full
            && self.text_replay.as_ref().is_some_and(|replay| {
                let key = replay.key();
                self.newer_origin().is_some_and(|at| {
                    at.index == key.index
                        && at.source == key.source
                        && (at.row < replay.rows() || at.part != 0)
                })
            })
    }
    /// Release before a miss starts assembling another owner payload. Marks
    /// and source share existing metadata/decoder scratch, not a second cache.
    pub fn release_text_replay(&mut self) {
        if let Some(replay) = self.text_replay.take() {
            drop(replay.into_source());
        }
        self.text_metadata = 0;
    }
    fn adopt_text_replay(&mut self, replay: Option<TextReplay>) {
        if let Some(replay) = replay {
            self.release_text_replay();
            self.text_metadata = replay.metadata_bytes();
            self.text_replay = Some(replay);
        }
    }
    fn prune_text_replay(&mut self) {
        if let Some(replay) = &self.text_replay {
            let key = replay.key();
            let matches = |at: Origin| at.index == key.index && at.source == key.source;
            if self.display.map(|at| at.0) != Some(key.revision)
                || !(self.origin().is_some_and(matches) || self.newer_origin().is_some_and(matches))
            {
                self.release_text_replay();
            }
        }
    }
    fn replay_text_row(&mut self, text: TextRow) {
        self.source = text.row.origin;
        self.blank = text.gap;
        self.text_row(text.row);
    }
    #[cfg(test)]
    pub(crate) fn text_replay_stats(&self) -> Option<(text_replay::Counts, usize)> {
        self.text_replay
            .as_ref()
            .map(|replay| (replay.counts(), replay.allocation()))
    }
    /// Imports the preceding contiguous interval into this same window. Older
    /// movement evicts the newer edge, and it never builds a detached, unbounded
    /// head.
    pub fn prepend(&mut self, mut chunk: Core, start: u64) {
        self.preview_rows = 0;
        let before_scan = chunk.before_scan;
        self.adopt_text_replay(chunk.text_replay.take());
        if chunk.body.is_empty() {
            self.retract(start);
            self.finish_before(before_scan);
            self.prune_text_replay();
            return;
        }
        let spacer = |row: &Row| {
            row.origin.is_none()
                && matches!(row.kind, RowKind::Paragraph)
                && row.line.0.iter().all(|(_, text)| text.is_empty())
        };
        if chunk.body.last().is_some_and(spacer) && self.body.first().is_some_and(spacer) {
            chunk.body.truncate(chunk.body.len() - 1);
        }
        self.first_start = start;
        self.adopt(0..0, chunk, true);
        self.finish_before(before_scan);
        self.prune_text_replay();
    }
    /// Forward movement appends only the absent source interval and retires
    /// the older edge. It never jumps straight to the newest owner tail, so
    /// the window stays detached until Latest.
    pub fn append_refill(&mut self, mut chunk: Core) {
        let end = self.body.len();
        self.adopt_text_replay(chunk.text_replay.take());
        self.adopt(end..end, chunk, false);
        self.detached = true;
        self.prune_text_replay();
    }
    /// Every page or block of details joins the window here: `chunk`'s rows
    /// replace `range`, each row from there on takes a fresh id with its fold
    /// target, and the window is counted again, evicting its newer edge when
    /// `older`, else its older one.
    fn adopt(&mut self, range: Range<usize>, chunk: Core, older: bool) {
        let Core {
            body,
            groups,
            mut folds,
            ..
        } = chunk;
        let added = body.len();
        for row in &self.body[range.clone()] {
            self.folds.remove(&row.id);
        }
        // Every imported target is correlated before ids are rebased. Existing
        // rows keep their targets, even when two headers look alike.
        let mut targets: Vec<_> = body.iter().map(|row| folds.remove(&row.id)).collect();
        targets.extend(
            self.body[range.end..]
                .iter()
                .map(|row| self.folds.remove(&row.id)),
        );
        self.body.splice(range.clone(), body.into_vec());
        self.groups.extend(groups);
        for (row, target) in self.body[range.start..].iter_mut().zip(targets) {
            row.id = self.next_row;
            self.next_row = self.next_row.wrapping_add(1);
            if let Some(key) = target {
                self.folds.insert(row.id, key);
            }
        }
        let shift = |index: usize| match index >= range.end {
            true => range.start + added + index - range.end,
            false => index.min(range.start),
        };
        if let Some(group) = &mut self.group {
            group.start = shift(group.start);
        }
        self.user_row = self.user_row.map(shift);
        if !older {
            // The newest user message's first row may have come with it.
            let users = |index: usize| matches!(self.body[index].kind, RowKind::User);
            if let Some(index) = (range.start..range.start + added)
                .rev()
                .find(|&index| users(index) && (index == 0 || !users(index - 1)))
            {
                self.user_row = Some(index);
            }
        }
        self.body_bytes = self.body.iter().map(Row::bytes).sum();
        self.body_metadata = self.body.iter().map(Row::metadata_bytes).sum();
        self.trim_edge(older);
        self.window_first = self.body.first().map_or(self.next_row, |row| row.id);
        self.body_gen = self.body_gen.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    fn finish_before(&mut self, scan: Option<BeforeScan>) {
        self.before_scan = scan.or(self.before_scan).filter(|scan| {
            self.display.map(|display| display.0) == Some(scan.revision)
                && self.origin() == Some(scan.origin)
        });
        if self.before_scan.is_some_and(|scan| scan.first == 0) {
            self.done();
        }
    }
    /// The concrete oldest rendered source position, independent of hit ids
    /// and repeated eviction events. A spacing-only seam is not a logical row.
    pub fn origin(&self) -> Option<Origin> {
        self.body.iter().find_map(|row| row.origin)
    }
    /// A header may summarize sources newer than its own origin. Refill the
    /// complete block before slicing a byte prefix of its materialized header.
    pub fn before_index(&self, origin: Origin) -> u64 {
        if let Some(scan) = self.before_scan.filter(|scan| {
            scan.origin == origin && self.display.map(|display| display.0) == Some(scan.revision)
        }) {
            return scan.first;
        }
        if origin.index == u64::MAX {
            return self.live_source.map_or(0, |source| source.records);
        }
        self.body
            .iter()
            .find(|row| row.origin == Some(origin))
            .and_then(|row| self.folds.get(&row.id))
            .and_then(|key| self.groups.get(key))
            .map_or(origin.index + 1, |group| group.through)
    }
    /// The seam a page older, or `newer`, than this window starts from.
    pub fn seam(&self, newer: bool) -> Option<Origin> {
        if newer {
            self.newer_origin()
        } else {
            self.origin()
        }
    }
    /// A throwaway canvas that resolves one provisional link destination.
    pub(crate) fn link_canvas(
        source: &lh_core::projection::LiveSource,
        query: (u64, Option<usize>, usize),
    ) -> Core {
        let mut core = Core::new(Default::default(), 0);
        core.display = Some((source.revision, 0, source.records));
        core.next_display = source.records;
        core.link_query = Some(query);
        core
    }
    /// A staging canvas for one page beside this window, in half its budget.
    pub fn page_canvas(&self) -> Core {
        Core::new(
            self.meta.clone(),
            (self.budget() / 2).clamp(4, 2 * 1024 * 1024),
        )
    }
    /// The next exact byte seam, not a screen row or rebased interaction id.
    pub fn newer_origin(&self) -> Option<Origin> {
        let row = self.body.iter().rev().find(|row| row.origin.is_some())?;
        let mut origin = row.origin?;
        if row.part.end < row.part.total {
            origin.part = row.part.end;
        } else {
            origin.row += 1;
            origin.part = 0;
        }
        Some(origin)
    }
    pub fn seed_after(&mut self, owner: &Core, origin: Origin) {
        self.opened = owner.opened.clone();
        self.after = Some(origin.position());
        self.retain_older = true;
        // A known end of text is a semantic-context fallback, not a new index.
        self.text_target = (origin.index != u64::MAX
            && owner.text_replay.as_ref().is_none_or(|replay| {
                replay.key().index != origin.index || origin.row < replay.rows()
            }))
        .then_some(origin);
    }
    /// Only an evicted live prefix reads the live lines again; at its first row the
    /// ordinary preceding canonical interval remains the next source.
    pub fn live_source(&self) -> Option<lh_core::projection::LiveSource> {
        self.live_source
    }
    pub fn live_before_source(&self, origin: Origin) -> Option<lh_core::projection::LiveSource> {
        (origin.index == u64::MAX && (origin.row != 0 || origin.part != 0))
            .then_some(self.live_source)
            .flatten()
    }
    pub fn live_refill_source(
        &self,
        origin: Origin,
        newer: bool,
    ) -> Option<lh_core::projection::LiveSource> {
        if newer {
            (origin.index == u64::MAX)
                .then_some(self.live_source)
                .flatten()
        } else {
            self.live_before_source(origin)
        }
    }
    pub(crate) fn live_refill_begin(
        &mut self,
        origin: Origin,
        newer: bool,
    ) -> Result<crate::replay::Replay> {
        // A host may enter live text after completing an empty canonical
        // forward interval. Keep its canonical seam as the adoption fence;
        // all provisional rows sort after that seam without skipping a prefix.
        let source = if newer {
            self.live_source
        } else {
            self.live_before_source(origin)
        }
        .ok_or(Error::new("SessionChanged"))?;
        self.release_text_replay();
        let mut core = self.page_canvas();
        core.display = self.display;
        core.next_display = source.records;
        core.last = self.live_spacing;
        if newer {
            core.seed_after(self, origin);
        } else {
            core.seed_before(origin);
        }
        crate::replay::Replay::live(
            crate::replay::Target::page(newer),
            Some(origin),
            source,
            core,
        )
    }
    /// Freeze only the materialized interval while a staged source read runs.
    /// Authority facts continue; missing newer text is restored by its owner.
    pub fn freeze_window(&mut self) {
        self.preview_rows = 0;
        self.detached = true;
    }
    /// Preserve the writer's physical line provenance before folding a delta.
    pub fn followed_live(
        &mut self,
        event: Event,
        at: u64,
        position: lh_core::projection::LivePosition,
        now: Moment,
    ) {
        self.release_text_replay();
        if !self.detached && matches!(event, Event::Text { .. }) && !self.live_stream {
            self.live_spacing = self.last;
            self.live_source =
                self.display
                    .map(|(revision, _, _)| lh_core::projection::LiveSource {
                        revision,
                        at,
                        run: position.run,
                        start: position.start,
                        through: position.end,
                        records: self.next_display,
                    });
        } else if !self.detached
            && let Some(source) = &mut self.live_source
            && source.run == position.run
        {
            source.through = position.end;
        }
        self.update(event, now);
    }
    /// Where unfinished reply text stands: after the records, in its live source.
    fn live_origin(&self) -> Origin {
        Origin {
            index: u64::MAX,
            row: self.stream_rows,
            part: 0,
            source: self.provisional_source(),
        }
    }
    fn provisional_source(&self) -> lh_core::projection::Source {
        self.live_source
            .map_or(Default::default(), |source| lh_core::projection::Source {
                start: source.start,
                end: source.at,
                slot: source.run,
            })
    }
    pub fn before_context(&mut self, owner: &Core, origin: Origin) {
        self.opened = owner.opened.clone();
        self.before_header = owner
            .body
            .iter()
            .find(|row| row.origin == Some(origin))
            .is_some_and(|row| owner.is_header(row.id));
        self.seed_before(origin);
        self.text_target =
            (!self.before_header && (origin.row != 0 || origin.part != 0)).then_some(origin);
    }
    /// Materialize only positions strictly before this seam. The record that
    /// owns it is replayed too, so readback can recover an evicted record prefix.
    pub fn seed_before(&mut self, origin: Origin) {
        self.before = Some(origin);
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
        if self.detached {
            return Vec::new();
        }
        let mut rows = Vec::new();
        // Provisional text is already in the same bounded body. Only
        // independently bounded running calls and pending prompts live here.
        let asked = self
            .asking
            .front()
            .map(|ask| ask.question.tool_call_id.as_str());
        let running = (self.calls.iter()).filter(|call| Some(call.id.as_str()) != asked);
        // A folded block counts its running calls in its header, and its
        // time grows with theirs; no command shows until the reader opens it.
        if let Some(group) = self.live_header() {
            let mut group = group.clone();
            group.elapsed += (self.calls.iter())
                .map(|call| Duration::from_millis(now.since(call.since)))
                .sum::<Duration>();
            if self.last.is_some_and(|last| last != Spacing::Call) {
                rows.push(Row::new(0, RowKind::Paragraph, Line(Vec::new())));
            }
            let mut header = Row::new(LIVE_HEADER, header_kind(&group), self.header(&group, false));
            header.origin = group.origin;
            rows.push(header);
        }
        let running = running.filter(|_| self.live_header().is_none());
        let count = running.clone().count();
        let calls: Vec<Row> = (running.enumerate())
            .map(|(index, call)| {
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
                        artifact: call.store.clone(),
                    },
                    branch(line, index + 1 == count),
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
    fn clear_preview(&mut self) {
        if self.preview_rows == 0 {
            return;
        }
        let first = self
            .body
            .len()
            .saturating_sub(std::mem::take(&mut self.preview_rows));
        self.body_bytes -= self.body[first..].iter().map(Row::bytes).sum::<usize>();
        self.body_metadata -= self.body[first..]
            .iter()
            .map(Row::metadata_bytes)
            .sum::<usize>();
        self.body.truncate(first);
        self.body.tidy(
            self.body_metadata,
            WINDOW_METADATA.saturating_sub(self.text_metadata),
        );
        self.window_first = self.body.first().map_or(self.next_row, |row| row.id);
        self.body_gen = self.body_gen.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
    }
    /// Materialize unfinished Markdown into the one source-piece window too.
    /// Raw lookahead remains bounded, but no escaped live row is exempt from
    /// the 4 MiB/metadata/piece charges and no page-only 64 KiB clip loses text.
    fn refresh_preview(&mut self) {
        // A forward staging core is flushed before adoption: a preview there
        // would only fill its window and turn the flushed rows away.
        if !self.live_stream
            || self.detached
            || self.recording
            || self.replaying
            || self.retain_older
            || self.preview_rows != 0
        {
            return;
        }
        let mut rows = Vec::new();
        if let Some(row) = self.blocks.pending() {
            rows.push(row);
        }
        if !self.stream.is_empty() {
            rows.push(Row::new(
                0,
                RowKind::Paragraph,
                Line::raw(self.stream_style, safe(&self.stream)),
            ));
        }
        if rows.is_empty() {
            return;
        }
        let previous = self.source;
        let spacing = self.last;
        self.last = Some(Spacing::Text);
        self.source = Some(self.live_origin());
        let next = self.next_row;
        if (self.blank || spacing.is_some_and(|space| space != Spacing::Text))
            && !self.body.is_empty()
        {
            self.append_piece(Row::new(0, RowKind::Paragraph, Line(Vec::new())));
        }
        for row in rows {
            self.append_row(row);
        }
        self.preview_rows = (self.next_row.wrapping_sub(next) as usize).min(self.body.len());
        self.source = previous;
        self.last = spacing;
    }
    /// One blank line before a turn, unless it is the first thing shown or
    /// the row above it is blank already.
    pub fn gap(&mut self) {
        let blank = self
            .body
            .last()
            .is_some_and(|row| matches!(row.kind, RowKind::Paragraph) && row.line.0.is_empty());
        if !blank && (self.printed || !self.body.is_empty()) {
            self.close_group();
            self.last = None;
            self.spacer();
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
    /// One row of a block of calls: it folds under the block's header at
    /// once, and shows only while the reader holds the block open.
    fn call_row(&mut self, call: &Call, line: Line, elapsed: Option<u64>, attention: bool) {
        if self.detached {
            return;
        }
        let group = self.open_group(Some(&call.id));
        group.calls += 1;
        group.running = group.running.saturating_sub(1);
        group.attention |= attention;
        group.elapsed += Duration::from_millis(elapsed.unwrap_or(0));
        let kind = RowKind::Call {
            tool: CallTool::of(call.tool),
            status: match attention {
                true => CallStatus::Attention,
                false => CallStatus::Done,
            },
            artifact: call.store.clone(),
        };
        self.block_row(Spacing::Call, kind, branch(line, false));
        if let Some(group) = &mut self.group {
            group.rows += 1;
        }
        self.refold();
    }
    /// Calls a reply asks for: the block's header counts them from the
    /// start, and the tail shows them running under it.
    fn announce(&mut self, calls: &[lh_core::conversation::Call]) {
        let Some(first) = calls.first() else {
            return;
        };
        if self.detached {
            return;
        }
        let group = self.open_group(Some(&first.id));
        group.running += calls.len();
        self.refold();
    }
    /// A row of the model's thinking between calls: part of the same block,
    /// which is why it costs no room once the block folds, and its header
    /// counts what the thinking took.
    fn think_row(&mut self, took: Duration, thought: u64) {
        if self.detached {
            return;
        }
        let kind = RowKind::Call {
            tool: CallTool::Shell,
            status: CallStatus::Done,
            artifact: None,
        };
        let group = self.open_group(None);
        group.thoughts += 1;
        group.thinking += took;
        group.thought = group.thought.saturating_add(thought);
        let text = format!("thought {}", thinking(took, thought));
        self.block_row(
            Spacing::Call,
            kind,
            branch(Line::raw(Style::Secondary, text), false),
        );
        if let Some(group) = &mut self.group {
            group.rows += 1;
        }
        self.refold();
    }
    /// The block the next row of calls belongs to, opened with a call's id
    /// when it has none yet. A block keeps `BLOCK` rows at most: what it
    /// holds so far folds before the next row joins it.
    fn open_group(&mut self, key: Option<&str>) -> &mut Group {
        if self.group.as_ref().is_some_and(|group| group.rows >= BLOCK) {
            self.close_group();
        }
        let start = self.body.len();
        let origin = self.source;
        let context = self.context;
        let next = self.next_row;
        let group = self.group.get_or_insert_with(|| Group {
            start,
            origin,
            context,
            ..Group::default()
        });
        if group.first.is_empty() {
            // A diagnostic canvas's block of thinking alone has no source:
            // the id its header takes keys it.
            group.first = match (group.origin, key) {
                (Some(at), _) => format!("{}:{}", at.index, at.row),
                (None, Some(key)) => key.to_owned(),
                (None, None) => format!("#{next}"),
            };
        }
        if let Some(at) = origin {
            group.through = at.index + 1;
        }
        group
    }
    /// Fold the open block again: its header, rebuilt from what the block
    /// holds now, stands over the rows it printed, which stay only while the
    /// reader holds the block open. The header is there from the block's
    /// first row, and counts what runs while the turn does.
    fn refold(&mut self) {
        if self.detached {
            return;
        }
        let Some(group) = self.group.clone() else {
            return;
        };
        // The blank that sets the block apart stays where it is; the header
        // takes the place of the calls under it. Without one, the row before
        // the block keeps its spacing, and `block` adds the blank.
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
        let key = group_key(&group);
        // Moving expanded rows, not cloning them, leaves even giant commands
        // with one resting owner. The header they stood under is rebuilt.
        let mut expanded = self.body.split_off(keep.min(self.body.len()));
        expanded.retain(|row| match self.folds.get(&row.id) == Some(&key) {
            true => {
                self.folds.remove(&row.id);
                false
            }
            false => true,
        });
        self.body_bytes = (self.body.iter()).map(Row::bytes).sum();
        self.body_metadata = self.body.iter().map(Row::metadata_bytes).sum();
        let opened = self.opened.contains(&key);
        if opened {
            // The last item turns the tree's corner, unless calls still run
            // under it.
            let mut items: Vec<_> = (expanded.iter_mut())
                .filter_map(|row| row.line.0.first_mut())
                .filter(|span| span.1 == BRANCH || span.1 == LAST)
                .collect();
            let count = items.len();
            for (index, span) in items.iter_mut().enumerate() {
                let corner = index + 1 == count && group.running == 0;
                span.1 = if corner { LAST } else { BRANCH }.into();
            }
        }
        self.live_gen = self.live_gen.wrapping_add(1);
        if self.live_header().is_some() {
            // The live rows show the header while the calls run.
            self.last = last;
            self.groups.insert(
                key,
                Details {
                    origin: group.origin,
                    context: group.context,
                    through: group.through,
                },
            );
            self.prune_groups();
            self.generation = self.generation.wrapping_add(1);
            self.body_gen = self.body_gen.wrapping_add(1);
            return;
        }
        let kind = header_kind(&group);
        // The blank before the block is not the header a click turns.
        if last.is_some_and(|last| last != Spacing::Call) {
            self.spacer();
        }
        self.last = Some(Spacing::Call);
        let mut header = Row::new(0, kind, self.header(&group, opened));
        header.origin = group.origin;
        let first_header = self.next_row;
        self.append_row(header);
        for row in &self.body {
            if row.id >= first_header {
                self.folds.insert(row.id, key.clone());
            }
        }
        if opened {
            for row in expanded.drain(..) {
                self.append_piece(row);
            }
        }
        self.groups.insert(
            key,
            Details {
                origin: group.origin,
                context: group.context,
                through: group.through,
            },
        );
        self.prune_groups();
        self.last = Some(Spacing::Call);
        self.generation = self.generation.wrapping_add(1);
        self.body_gen = self.body_gen.wrapping_add(1);
    }
    /// The block ends: a row the user can read follows it. Calls it announced
    /// and never answered leave its count, and a block that answered nothing
    /// leaves no header at all.
    fn close_group(&mut self) {
        if self.detached {
            return;
        }
        let Some(group) = &mut self.group else {
            return;
        };
        self.sealed |= self.refill.as_ref() == Some(&group.first);
        if group.running > 0 {
            group.running = 0;
            match group.rows {
                0 => self.unfold_header(),
                _ => self.refold(),
            }
        }
        self.group = None;
    }
    /// Take the open block's header, and the blank it brought, back out of
    /// the window: nothing it announced was answered in it.
    fn unfold_header(&mut self) {
        let Some(group) = self.group.as_ref() else {
            return;
        };
        let key = group_key(group);
        for row in self.body.split_off(group.start.min(self.body.len())) {
            self.folds.remove(&row.id);
        }
        self.body_bytes = (self.body.iter()).map(Row::bytes).sum();
        self.body_metadata = self.body.iter().map(Row::metadata_bytes).sum();
        self.last = self.body.last().map(|row| row.space);
        self.groups.remove(&key);
        self.prune_groups();
        self.generation = self.generation.wrapping_add(1);
        self.body_gen = self.body_gen.wrapping_add(1);
    }
    /// What a block folds into: how many calls it made and what they took,
    /// how often and long the model thought between them and the tokens it
    /// spent, and the arrow a click turns. A call that failed keeps the count
    /// in the accent, so folding never hides it.
    /// The block whose header the live rows show: folded, with calls still
    /// running.
    fn live_header(&self) -> Option<&Group> {
        let group = self.group.as_ref()?;
        (!self.detached && group.running > 0 && !self.opened.contains(&group_key(group)))
            .then_some(group)
    }
    fn header(&self, group: &Group, opened: bool) -> Line {
        let count = match group.attention {
            true => Style::Accent,
            false => Style::Secondary,
        };
        let arrow = if opened { " ▾ " } else { " ▸ " };
        let mut line = Line::raw(Style::Secondary, arrow.into());
        let calls = group.calls + group.running;
        let mut parts = Vec::new();
        if calls > 0 {
            let mut part = vec![(count, plural(calls, "call"))];
            if group.elapsed > Duration::ZERO {
                part.push((
                    Style::Secondary,
                    format!(" {}", duration(group.elapsed, true)),
                ));
            }
            parts.push(part);
        }
        if group.thoughts > 0 {
            let text = format!(
                "{} {}",
                plural(group.thoughts, "thought"),
                thinking(group.thinking, group.thought)
            );
            parts.push(vec![(Style::Secondary, text)]);
        }
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                line.0.push((Style::Secondary, " · ".into()));
            }
            line.0.extend(part);
        }
        line
    }
    /// The block a header row folds or opens. `None` for a row that names
    /// nothing, and for a finished call whose artifact a click opens instead.
    pub fn fold_key(&self, id: u64) -> Option<String> {
        match id {
            LIVE_HEADER => self.live_header().map(group_key),
            _ => {
                let row = self.body.iter().find(|row| row.id == id)?;
                if matches!(
                    row.kind,
                    RowKind::Call {
                        artifact: Some(_),
                        ..
                    }
                ) {
                    return None;
                }
                self.folds.get(&id).cloned()
            }
        }
    }
    /// A click on the transcript row `id`: the file a finished call wrote, or
    /// the block of calls a header row folds or opens. `Relay` says the rows
    /// changed under the reader, which is how a folded block comes back and an
    /// open one folds.
    pub fn row_click(&mut self, id: u64) -> Action {
        let key = match id {
            LIVE_HEADER => self.live_header().map(group_key),
            _ => {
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
                self.folds.get(&id).cloned()
            }
        };
        let Some(key) = key else {
            return Action::None;
        };
        let Some(details) = self.groups.get(&key) else {
            return Action::None;
        };
        // A block whose calls still run has only its answered calls in the
        // log: the rest of its rows are this view's. Closing it, or opening one
        // with no answered call to show, turns it here; opening one with rows
        // to show reads them back like any block.
        let live = self.group.as_ref().is_some_and(|group| group.first == key);
        let unanswered = self.group.as_ref().is_some_and(|group| group.rows == 0);
        if live && (self.opened.contains(&key) || unanswered) {
            if !self.opened.remove(&key) {
                self.opened.insert(key.clone());
            }
            if self.detail.as_ref().is_some_and(|query| query.key == key) {
                self.detail = None;
            }
            self.refold();
            return Action::Relay;
        }
        let Some(origin) = details.origin else {
            // A diagnostic canvas has no source owner. Its caller may refold
            // its own explicit input; production views always carry origins.
            if !self.opened.remove(&key) {
                self.opened.insert(key.clone());
            }
            if self.group.as_ref().is_some_and(|group| group.first == key) {
                self.refold();
            }
            return Action::Relay;
        };
        let Some((revision, _, _)) = self.display else {
            return Action::None;
        };
        let opened = !self
            .detail
            .as_ref()
            .filter(|query| query.key == key)
            .map_or(self.opened.contains(&key), |query| query.opened);
        self.detail_serial = self.detail_serial.wrapping_add(1);
        self.detail = Some(Detail {
            revision,
            first: details.context,
            records: details.through,
            id,
            key,
            origin,
            opened,
            serial: self.detail_serial,
        });
        Action::Relay
    }
    /// Hold the block keyed `key` open before it begins: its rows show as
    /// they land, as if the reader had opened it. A block without a source
    /// is keyed by its first call's id.
    pub fn open_block(&mut self, key: &str) {
        self.opened.insert(key.into());
    }
    pub fn detail_query(&self) -> Option<&Detail> {
        self.detail.as_ref()
    }
    pub fn is_header(&self, id: u64) -> bool {
        match id {
            LIVE_HEADER => self.live_header().is_some(),
            _ => self.folds.contains_key(&id),
        }
    }
    pub fn detail_failed(&mut self, query: &Detail) {
        if self.detail.as_ref() == Some(query) {
            self.detail = None;
        }
    }
    pub fn detail_begin(&mut self, query: Detail) -> Result<crate::replay::Replay> {
        if self.detail.as_ref() != Some(&query)
            || self.display.map(|display| display.0) != Some(query.revision)
        {
            return Err(Error::new("ProjectionDetail"));
        }
        self.release_text_replay();
        let head = lh_core::Head {
            revision: query.revision,
            first: query.first,
            records: query.records,
            total_records: query.records,
            open: true,
            ..Default::default()
        };
        let mut core = Core::new(self.meta.clone(), self.budget() / 2);
        core.seed_begin(&mut Local::default(), &head, &Program::default());
        core.opened = self.opened.clone();
        if query.opened {
            core.opened.insert(query.key.clone());
        } else {
            core.opened.remove(&query.key);
        }
        core.after = Some(query.origin.position());
        core.detail = Some(query.clone());
        core.refill = Some(query.key.clone());
        core.retain_older = true;
        crate::replay::Replay::records(crate::replay::Target::Detail(query), None, head, core)
    }
    /// Adopts only a completed refill whose header still exists. Old responses
    /// cannot consume a newer click, edit revision, or imported target.
    pub fn detail_end(&mut self, mut replay: crate::replay::Replay) -> Result<()> {
        let query = replay
            .detail()
            .ok_or(Error::new("ProjectionDetail"))?
            .clone();
        let query = &query;
        if replay.need().is_some()
            || self.detail.as_ref() != Some(query)
            || self.display.map(|display| display.0) != Some(query.revision)
            || self.fold_key(query.id).as_deref() != Some(query.key.as_str())
        {
            return Err(Error::new("ProjectionDetail"));
        }
        // A block whose calls still run keeps no row of its own in the window:
        // its header stands in the live tail, so what it refilled lands after
        // everything shown. Closing the canvas there would seal it against
        // rows the block has yet to answer with.
        let live = query.id == LIVE_HEADER;
        if !live {
            replay.canvas.close_group();
        }
        let chunk = replay.canvas;
        let first = match self
            .body
            .iter()
            .position(|row| self.folds.get(&row.id) == Some(&query.key))
        {
            Some(first) => first,
            None if live => self.body.len(),
            None => return Err(Error::new("ProjectionDetail")),
        };
        let headers = match live {
            true => 0,
            false => self.body[first..]
                .iter()
                .take_while(|row| self.folds.get(&row.id) == Some(&query.key))
                .count(),
        };
        let details = self
            .groups
            .get(&query.key)
            .ok_or(Error::new("ProjectionDetail"))?;
        let mut end = first + headers;
        // Derive the visible extent from sources, not a historical piece count:
        // prepend/eviction may have split this same expanded block's header.
        while let Some(row) = self.body.get(end) {
            if !matches!(row.kind, RowKind::Call { .. })
                || self.folds.contains_key(&row.id)
                || row.origin.is_none_or(|at| {
                    at.index >= details.through || at.position() < query.origin.position()
                })
            {
                break;
            }
            end += 1;
        }
        if !chunk.folds.values().any(|key| key == &query.key) {
            return Err(Error::new("ProjectionDetail"));
        }
        if query.opened {
            self.opened.insert(query.key.clone());
        } else {
            self.opened.remove(&query.key);
        }
        self.detail = None;
        // Expanding an older block keeps its beginning, evicting the newer
        // edge. The missing latest edge returns only through its owner seed.
        // A running block is the newest thing shown: it keeps its end instead.
        self.adopt(first..end, chunk, !live);
        // The block still open counts what runs now, which its refill cannot.
        if self
            .group
            .as_ref()
            .is_some_and(|group| group.first == query.key)
        {
            self.refold();
        }
        Ok(())
    }

    /// What `/help` shows: the keys, then the commands, in two columns where
    /// the screen has the room, and what a row does under its name where it
    /// has not. Two spaces part the columns, as in the help text they come
    /// from, and a description breaks at a space, never inside a word.
    pub(crate) fn help_for(&mut self, capabilities: crate::router::Capabilities) {
        if !self.body.is_empty() {
            self.row(Line(Vec::new()));
        }
        self.row(Line::new(Style::Accent, "keys"));
        for (key, actions) in self.keys.clone().help(|bound| capabilities.binding(bound)) {
            self.row(
                Line::new(Style::Plain, &key.name()).and(Style::Secondary, format!("  {actions}")),
            );
        }
        self.row(Line(Vec::new()));
        self.row(Line::new(Style::Accent, "commands"));
        for item in crate::pick::commands(&self.aliases)
            .into_iter()
            .filter(|item| capabilities.command(&item.value))
        {
            self.row(
                Line::new(Style::Plain, &format!("/{}", item.label))
                    .and(Style::Secondary, format!("  {}", item.detail)),
            );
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
        self.block(space, Row::new(0, kind, line));
    }
    fn block(&mut self, space: Spacing, row: Row) {
        if !matches!(row.kind, RowKind::Call { .. }) {
            self.close_group();
        }
        if self.last.replace(space).is_some_and(|last| last != space) {
            self.spacer();
        }
        self.append_row(row);
    }
    fn spacer(&mut self) {
        if self.before.is_some_and(|before| {
            self.source
                .is_some_and(|at| at.position() >= before.position())
        }) {
            return;
        }
        let source = self.source.take();
        let mut row = Row::new(0, RowKind::Paragraph, Line(Vec::new()));
        row.origin = source.filter(|at| at.index == u64::MAX);
        self.append_row(row);
        self.source = source;
    }
    fn append(&mut self, kind: RowKind, line: Line) {
        self.append_row(Row::new(0, kind, line));
    }
    fn append_row(&mut self, mut row: Row) {
        if self.detached || self.sealed {
            return;
        }
        if row.origin.is_none() {
            row.origin = self.source;
        }
        if let Some(source) = &mut self.source
            && row
                .origin
                .is_some_and(|at| at.position() == source.position())
        {
            source.row += 1;
        }
        if self.after.is_some_and(|after| {
            row.origin
                .is_none_or(|at| (at.index, at.row) < (after.0, after.1))
        }) {
            return;
        }
        if self.before.is_some_and(|before| {
            row.origin
                .is_some_and(|at| at.position() >= before.position())
        }) {
            return;
        }
        if let Some((wanted, cell, ordinal)) = self.link_query
            && row.origin.is_some_and(|at| at.row == wanted)
        {
            let links = match cell {
                Some(column) => match &row.kind {
                    RowKind::Table { cells, .. } => cells.get(column).map(|cell| &cell.links),
                    _ => None,
                },
                None => Some(&row.links),
            };
            self.link_reply = links
                .and_then(|links| links.get(ordinal))
                .map(|link| link.href.clone());
        }
        let stop = self.before.and_then(|before| {
            row.origin
                .filter(|at| (at.index, at.row) == (before.index, before.row))
                .map(|_| before.part)
        });
        let start = self.after.and_then(|after| {
            row.origin
                .filter(|at| (at.index, at.row) == (after.0, after.1))
                .map(|_| after.2)
        });
        crate::continuation::fragments(row, self.budget(), start, stop, |row| {
            self.append_piece(row)
        });
    }
    fn append_piece(&mut self, mut row: Row) {
        if self.retain_older && self.refill_full {
            return;
        }
        row.id = self.next_row;
        self.next_row = self.next_row.wrapping_add(1);
        row.space = self.last.unwrap_or_default();
        let user = matches!(row.kind, RowKind::User)
            && self
                .body
                .last()
                .is_none_or(|row| !matches!(row.kind, RowKind::User));
        if self.body.is_empty() {
            self.window_first = row.id;
        }
        self.body_bytes += row.bytes();
        self.body_metadata += row.metadata_bytes();
        self.body.push(row);
        if user {
            self.user_row = Some(self.body.len() - 1);
        }
        self.live_gen = self.live_gen.wrapping_add(1);
        self.trim();
    }
    fn trim(&mut self) {
        self.trim_edge(self.retain_older);
    }
    /// Byte and metadata bounds apply to imports and expansion as well as
    /// appends. The direction is the edge the reader moved toward, not an id.
    fn trim_edge(&mut self, older: bool) {
        let mut edge = if older { self.body.len() } else { 0 };
        let mut bytes = self.body_bytes;
        let mut metadata = self.body_metadata;
        let mut count = self.body.len();
        while count > 0
            && (bytes > self.budget()
                || metadata + self.text_metadata > WINDOW_METADATA
                || count > WINDOW_ROWS)
        {
            let index = if older { edge - 1 } else { edge };
            bytes -= self.body[index].bytes();
            metadata -= self.body[index].metadata_bytes();
            self.folds.remove(&self.body[index].id);
            if older {
                edge -= 1;
            } else {
                edge += 1;
            }
            count -= 1;
        }
        let removed = self.body.len() - count;
        if removed == 0 {
            self.body.tidy(
                self.body_metadata,
                WINDOW_METADATA.saturating_sub(self.text_metadata),
            );
            return;
        }
        if older {
            self.body.truncate(edge);
            self.refill_full |= self.retain_older;
            self.detached = !self.retain_older;
            self.user_row = self.user_row.filter(|index| *index < edge);
        } else {
            self.body.retire(edge);
            self.exhausted = false;
            self.before_scan = None;
            if let Some(group) = &mut self.group {
                group.start = group.start.saturating_sub(edge);
            }
            self.user_row = self.user_row.and_then(|index| index.checked_sub(edge));
            self.dropped = self.dropped.saturating_add(removed as u64);
        }
        self.prune_groups();
        self.body_bytes = bytes;
        self.body_metadata = metadata;
        self.body
            .tidy(metadata, WINDOW_METADATA.saturating_sub(self.text_metadata));
        if self.body.capacity() > 2 * WINDOW_ROWS {
            self.body.shrink_to(2 * WINDOW_ROWS);
        }
        self.body_gen = self.body_gen.wrapping_add(1);
        self.window_first = self.body.first().map_or(self.next_row, |row| row.id);
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// Only rows the window still owns can be clicked. Retiring a header
    /// releases that block's retained details without disabling other headers.
    fn prune_groups(&mut self) {
        let keys: BTreeSet<_> = self.folds.values().collect();
        let live = self.group.as_ref().map(group_key);
        self.groups
            .retain(|key, _| keys.contains(key) || live.as_ref() == Some(key));
        self.opened.retain(|key| {
            keys.contains(key)
                || self.detail.as_ref().is_some_and(|query| &query.key == key)
                || self.group.as_ref().is_some_and(|group| &group.first == key)
        });
    }
    /// The one note at the top of the window that says how many rows the
    /// budget dropped, so a reader knows the transcript is not the whole log.
    /// Rows read back from before the window stand in its place.
    pub fn earlier(&self) -> Option<Line> {
        if let Some(origin) = self.origin() {
            if self.exhausted {
                return None;
            }
            let (mut records, rows, part) = origin.position();
            if records == u64::MAX {
                records = self.live_source.map_or(0, |source| source.records);
            }
            if records == 0 && rows == 0 && part == 0 {
                return None;
            }
            let mut parts = Vec::new();
            if records > 0 {
                parts.push(plural(
                    usize::try_from(records).unwrap_or(usize::MAX),
                    "earlier record",
                ));
            }
            if rows > 0 {
                parts.push(format!(
                    "{} in this record",
                    plural(usize::try_from(rows).unwrap_or(usize::MAX), "earlier row")
                ));
            }
            if part > 0 {
                parts.push(format!("{part} earlier bytes in this row"));
            }
            return Some(Line::raw(
                Style::Secondary,
                format!("{} outside this view", parts.join(" · ")),
            ));
        }
        (self.dropped > 0).then(|| {
            Line::raw(
                Style::Secondary,
                format!(
                    "{} left this view",
                    plural(
                        usize::try_from(self.dropped).unwrap_or(usize::MAX),
                        "earlier row"
                    )
                ),
            )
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
        if self.detached {
            return;
        }
        let live = !self.recording && !self.replaying;
        if live {
            // Decoder output already has this validity bound. Enforce it at
            // the portable boundary too: a forged delta cannot grow pending
            // raw/escaped/Markdown buffers forever. Preserve the accepted
            // prefix and report invalid extra input; never clip a lawful reply.
            if text.len() > conversation::TEXT_LIMIT.saturating_sub(self.stream_bytes) {
                self.message = "ResponseLimit".into();
                return;
            }
            self.stream_bytes += text.len();
        }
        self.clear_preview();
        if style != self.stream_style {
            self.flush();
            self.stream_style = style;
        }
        let previous = self.source;
        if live {
            self.live_stream = true;
            self.source = Some(self.live_origin());
        }
        let mut complete = true;
        for (index, part) in text.split('\n').enumerate() {
            if index > 0 {
                self.flush_line();
                // Rows only move forward: a readback keeps none past its seam.
                if let (Some(before), Some(at)) = (self.before, self.source)
                    && at.position() >= before.position()
                {
                    break;
                }
            }
            let needed = self.stream.len().saturating_add(part.len());
            if needed > conversation::TEXT_LIMIT {
                self.message = "ProjectionLimit".into();
                complete = false;
                break;
            }
            if needed > self.stream.capacity() {
                let capacity = needed.next_power_of_two().min(conversation::TEXT_LIMIT);
                self.stream.reserve_exact(capacity - self.stream.len());
            }
            self.stream.push_str(part);
        }
        // Canonical ordinals belong to the outer record binder, not this live scope.
        if live {
            self.stream_rows = self.source.expect("provisional stream").row;
            self.source = previous;
        }
        if !complete {
            return;
        }
        self.live_gen = self.live_gen.wrapping_add(1);
        self.refresh_preview();
    }
    fn flush_line(&mut self) {
        let mut text = std::mem::take(&mut self.stream);
        // Line folding never re-enters stream/flush; restore the bounded scratch
        // after Markdown has borrowed it and retained its own raw lookahead.
        self.line(&text);
        text.clear();
        self.stream = text;
    }
    fn line(&mut self, text: &str) {
        // A blank row inside a fence is the code's own, not a paragraph break.
        let blank = safe_borrowed(text).trim().is_empty() && !self.blocks.fenced();
        let rows = match self.blocks.push(text, self.stream_style) {
            Ok(rows) => rows,
            Err(error) => {
                self.message = error.name().into();
                return;
            }
        };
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
            self.spacer();
        }
        self.begun = true;
        self.block(Spacing::Text, row);
    }
    pub fn flush(&mut self) {
        self.clear_preview();
        let previous = self.source;
        let live = self.live_stream;
        if live {
            self.source = Some(self.live_origin());
        }
        self.flush_line();
        for row in self.blocks.flush() {
            self.text_row(row);
        }
        (self.begun, self.blank) = (false, false);
        self.blocks = Blocks::default();
        if live {
            self.stream_rows = self.source.expect("provisional stream").row;
            self.source = previous;
        }
        self.live_gen = self.live_gen.wrapping_add(1);
    }
    /// Replace provisional output from live deltas with the checked durable
    /// record. This also restores canonical Attempt/Message ordering and exact
    /// owner origins, without retaining the entire streamed message twice.
    fn commit_stream(&mut self) {
        // Frozen rows may stay visible, but their source can no longer admit
        // an outstanding read after canonical replacement or a retry drop.
        // Revoke it even when no transient parser remains to be cleared.
        self.live_source = None;
        self.live_spacing = None;
        if !self.live_stream {
            return;
        }
        self.preview_rows = 0;
        if self.detached {
            self.blocks = Blocks::default();
            self.stream.clear();
            self.live_stream = false;
            self.stream_bytes = 0;
            self.stream_rows = 0;
            return;
        }
        let provisional = |row: &Row| row.origin.is_some_and(|at| at.index == u64::MAX);
        if let Some(group) = &mut self.group {
            group.start -= self.body[..group.start.min(self.body.len())]
                .iter()
                .filter(|row| provisional(row))
                .count();
        }
        self.user_row = self.user_row.and_then(|index| {
            let row = self.body.get(index)?;
            (!provisional(row)).then(|| {
                index
                    - self.body[..index]
                        .iter()
                        .filter(|row| provisional(row))
                        .count()
            })
        });
        self.body.retain(|row| !provisional(row));
        self.body_bytes = self.body.iter().map(Row::bytes).sum();
        self.body_metadata = self.body.iter().map(Row::metadata_bytes).sum();
        self.last = self.body.last().map(|row| row.space);
        self.blocks = Blocks::default();
        self.stream.clear();
        self.live_stream = false;
        self.stream_bytes = 0;
        self.stream_rows = 0;
        self.streamed = false;
        self.begun = false;
        self.blank = false;
        self.body_gen = self.body_gen.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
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
    /// Queue disposition comes only from identity-fenced authority status;
    /// identical user text is never evidence that an admission was consumed.
    pub fn entered(&mut self, text: &str) {
        self.flush();
        self.gap();
        self.lines(text);
    }
    /// Full receipt metadata stays with the foreground until this succeeds.
    /// The host deduplicates by canonical session and durable receipt across
    /// worker/socket replacement, then acknowledges the frozen generation.
    pub fn recover(&mut self, entries: &[lh_core::authority::Returned]) -> Result<()> {
        let texts: Vec<_> = entries.iter().map(|entry| entry.text.as_str()).collect();
        self.prompt.recover(&texts)?;
        for entry in entries {
            self.retire_pending(&entry.receipt);
            self.note(if entry.fenced {
                "may have been processed; spend may have occurred; check before resending"
            } else if entry.text.is_empty() {
                "not processed"
            } else {
                "not processed; recovered prompt is in Up history"
            });
        }
        Ok(())
    }
    /// Prompts the turn never took come back to the prompt, above the draft.
    /// The combined editable display keeps its suffix if it cannot fit;
    /// each original prompt and the draft stay whole in bounded Up history.
    pub fn returned(&mut self, texts: Vec<String>) {
        let initial = self.pending.is_empty() && texts.len() == 1;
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
                let prompt = u128::from(self.turn.prompt);
                let share = (u128::from(self.turn.cached) * 100 + prompt / 2) / prompt;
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
        }
        if self.meta.cost {
            parts.extend(self.turn.cost());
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
    /// A cancel stopped the turn's own work while `children` of its children
    /// still run: the turn ends when they do, or when a cancel stops them.
    pub fn stopping(&mut self, children: u64) {
        let noun = if children == 1 { "child" } else { "children" };
        self.note(&format!(
            "stopping \u{b7} {children} {noun} still running \u{b7} cancel again to stop them"
        ));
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
    pub fn result(&mut self, call: &Call, message: &Message) {
        self.display_result(call, &lh_core::wire::RecordedMessage::from(message));
    }
    fn display_message(
        &mut self,
        message: &lh_core::wire::RecordedMessage,
        indexed_text: Option<String>,
        now: Moment,
    ) {
        if message.role == Role::Assistant {
            self.model_stopped();
            self.commit_stream();
        }
        if self.detached {
            return;
        }
        match message.role {
            Role::System => {}
            Role::User => self.user(message.content.as_deref().unwrap_or("")),
            Role::Assistant => {
                let recording = std::mem::replace(&mut self.recording, true);
                if let Some(text) = indexed_text {
                    // Same assistant setup/finalization as the ordinary fold.
                    // The parser owns complete text, so only its real EOF flushes.
                    self.clear_preview();
                    if self.stream_style != Style::Plain {
                        self.flush();
                        self.stream_style = Style::Plain;
                    }
                    self.stream = String::new();
                    self.release_text_replay();
                    self.text_metadata = text_replay::METADATA_LIMIT;
                    self.trim();
                    let at = self.source.expect("canonical paging source");
                    let key = TextKey {
                        revision: self.display.expect("canonical paging revision").0,
                        index: at.index,
                        source: at.source,
                    };
                    let entrance = self.last;
                    match TextReplay::new(key, text, Style::Plain, entrance, |row| {
                        self.replay_text_row(row)
                    }) {
                        Ok(replay) => {
                            debug_assert!(replay.source_bytes() <= conversation::TEXT_LIMIT);
                            self.text_metadata = replay.metadata_bytes();
                            self.text_replay = Some(replay);
                        }
                        Err(error) => {
                            self.text_metadata = 0;
                            self.message = error.name().into();
                        }
                    }
                    self.begun = false;
                    self.blank = false;
                    self.blocks = Blocks::default();
                    self.live_gen = self.live_gen.wrapping_add(1);
                } else {
                    if let Some(text) = message.content.as_deref() {
                        self.stream(Style::Plain, text);
                    }
                    self.flush();
                }
                self.recording = recording;
                self.streamed = false;
                for call in message.tool_calls.iter() {
                    let mut shown = Call::unread(call.id.clone(), now);
                    match call.tool(true, true, true) {
                        Ok(Tool::Shell(a)) => {
                            shown.command = a.command.unwrap_or_else(|| {
                                format!("load {:?}", a.load.as_deref().unwrap_or_default())
                            });
                            (shown.load, shown.store, shown.view) = (a.load, a.store, a.view);
                        }
                        Ok(Tool::Mcp(a)) => {
                            shown.command = conversation::mcp_text(&a);
                            shown.store = a.store;
                            shown.tool = "mcp";
                        }
                        Ok(Tool::Agent(a)) => {
                            shown.command = conversation::agent_text(&a.action);
                            shown.store = a.store;
                            shown.tool = "agent";
                        }
                        Err(_) => {}
                    }
                    self.calls.push(shown);
                }
                self.announce(&message.tool_calls);
            }
            Role::Tool => {
                let index = self
                    .calls
                    .iter()
                    .position(|call| Some(call.id.as_str()) == message.tool_call_id.as_deref());
                let call = index.map_or_else(
                    || Call::unread(String::new(), now),
                    |i| self.calls.remove(i),
                );
                self.display_result(&call, message);
            }
        }
    }
    /// A finished call: `$`, then the command,
    /// then metadata, all in secondary. The output itself stays in the file
    /// and is never printed. A status other than success needs attention.
    fn display_result(&mut self, call: &Call, message: &lh_core::wire::RecordedMessage) {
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
    pub fn set_status(&mut self, status: Option<lh_core::status::Status>, now: Moment) {
        if let Some(status) = &status {
            self.since = Some(Moment::from_millis(
                now.millis().saturating_sub(status.turn_elapsed_ms),
            ));
        }
        self.status = status;
        self.status_at = now;
    }

    pub fn turn_elapsed(&self, now: Moment) -> Option<u64> {
        self.status
            .as_ref()
            .map(|status| {
                status
                    .turn_elapsed_ms
                    .saturating_add(now.since(self.status_at))
            })
            .or_else(|| self.since.map(|since| now.since(since)))
    }

    pub fn update(&mut self, event: Event, now: Moment) {
        if matches!(
            &event,
            Event::Reset | Event::Dropped | Event::Text { .. } | Event::Record(_)
        ) {
            self.release_text_replay();
            self.text_target = None;
        }
        self.live_gen = self.live_gen.wrapping_add(1);
        self.clear_preview();
        self.update_event(event, now);
        self.refresh_preview();
    }
    fn update_event(&mut self, event: Event, now: Moment) {
        match event {
            Event::Status { status } => self.set_status(status, now),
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
            Event::Text { .. } if self.compacting => {}
            Event::Text { content } => {
                self.activity = Some(self.working());
                self.streamed = true;
                self.stream(Style::Plain, &content);
            }
            Event::Reasoning { .. } if self.compacting => {}
            Event::Reasoning { .. } => self.think(),
            // The terminal shows command effects on its status line.
            Event::Note { content } => self.note(&content),
            Event::Reset => {
                self.model_stopped();
                self.commit_stream();
                self.calls.clear();
                self.answered();
            }
            Event::Warning { content } => self.message = safe(&content),
            Event::Dropped => {
                self.commit_stream();
                self.note("dropped: the retry starts over");
            }
            Event::Compacting => {
                self.flush();
                self.compacting = true;
                self.activity = Some(self.working());
            }
            Event::Compacted { failure } => {
                self.flush();
                self.compacting = false;
                self.activity = Some(self.working());
                match failure.error {
                    None => {
                        self.usage.last = None;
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
        if let Some(display) = lh_core::wire::Recorded::from_record(&record) {
            self.display_record(display, now);
        }
        if let Record::Edit { messages, .. } = &record {
            for entry in messages {
                if let lh_core::record::Entry::New(message) = entry
                    && message.role != Role::System
                {
                    let message = lh_core::wire::RecordedMessage::from(&**message).into_owned();
                    self.display_record(lh_core::wire::Recorded::Message { message }, now);
                }
            }
        }
    }
    pub fn display_record(&mut self, record: lh_core::wire::Recorded, now: Moment) {
        self.live_gen = self.live_gen.wrapping_add(1);
        self.clear_preview();
        self.apply_record(record, now);
        self.refresh_preview();
    }
    fn apply_record(&mut self, record: lh_core::wire::Recorded, now: Moment) {
        let live = !self.replaying;
        if matches!(&record, lh_core::wire::Recorded::Message { message, .. } if message.role == Role::User
            || (self.group.is_none() && self.calls.is_empty() && message.role == Role::Assistant
                && message.content.as_deref().is_some_and(|text| !text.trim().is_empty())))
            && let Some(at) = self.source
        {
            self.context = at.index;
        }
        match record {
            lh_core::wire::Recorded::Diagnostic(diagnostic) => self.alert(&diagnostic.summary()),
            lh_core::wire::Recorded::Started { .. } => {
                self.model_stopped();
                self.turn = UsageTotal::default();
                if live {
                    self.activity = Some(self.working());
                }
            }
            lh_core::wire::Recorded::Attempt(attempt) => {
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
                    let thought = attempt
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.reasoning_tokens);
                    self.think_row(Duration::from_millis(ms), thought.unwrap_or(0));
                }
                if live && attempt.retry_ms.is_some() {
                    self.activity = Some("retrying");
                    self.message = attempt.error.unwrap_or("retry".into());
                }
            }
            lh_core::wire::Recorded::Warm(warm) => {
                warm.count(&mut self.warming_usage);
                self.warm_requests = self.warm_requests.saturating_add(1);
            }
            lh_core::wire::Recorded::Message { mut message, .. } => {
                let prompt = message.role == Role::User && message.prompt.is_some();
                if live && message.role == Role::User && message.prompt.is_none() {
                    let text = message.content.as_deref().unwrap_or("");
                    self.entered(text);
                } else if !(live && prompt) {
                    // Live, a compaction says so itself; a resume prompt is
                    // the harness's, not the user's.
                    let indexed_text = if self.replaying
                        && message.role == Role::Assistant
                        && self.group.is_none()
                        && self.calls.is_empty()
                        && self.source.is_some_and(|at| {
                            at.row == 0 && self.text_target.is_some_and(|target| {
                                at.index == target.index && at.source == target.source
                            })
                        })
                        // Only explicit paging pays this preflight. A giant
                        // raw row/cell keeps ordinary per-row rendering.
                        && message.content.as_deref().is_some_and(|text| {
                            let limit = self.budget().min(lh_core::projection::FRAGMENT_BYTES);
                            text.split('\n').all(|line| line.len() <= limit)
                        }) {
                        message.content.take().map(std::borrow::Cow::into_owned)
                    } else {
                        None
                    };
                    self.display_message(&message, indexed_text, now);
                }
            }
            lh_core::wire::Recorded::Edit { .. } | lh_core::wire::Recorded::Rewind { .. } => {
                self.flush();
                self.calls.clear();
                self.usage.last = None;
                let label = match record {
                    lh_core::wire::Recorded::Edit {
                        kind: lh_core::record::EditKind::Compaction,
                        tokens: Some([before, after]),
                    } => format!("compacted · {before} → {after}"),
                    lh_core::wire::Recorded::Edit {
                        kind: lh_core::record::EditKind::Compaction,
                        ..
                    } => "compacted".into(),
                    lh_core::wire::Recorded::Rewind { .. } => "rewound".into(),
                    _ => "context edit".into(),
                };
                self.note(&label);
            }
            lh_core::wire::Recorded::Done(lh_core::wire::Done {
                outcome,
                error,
                detail,
                timing,
                ..
            }) => {
                let ms = timing.total_ms;
                self.model_stopped();
                self.flush();
                // The end of a turn makes an unanswered call one that may
                // have run; only then is its row drawn, in its block, before
                // the turn's end.
                self.unanswered();
                self.end(outcome, error.as_deref(), ms);
                // Only a live, measured Done decides completion attention.
                // Replay and later status/finalization never ring a second time.
                if live && self.meta.notify && self.asking.is_empty() && ms >= 10_000 {
                    self.notify(match (outcome, error.as_deref()) {
                        (_, Some("Cancelled")) => "turn cancelled",
                        (_, Some(_)) => "turn failed",
                        (Some(Outcome::ApprovalRequired), None) => "approval required",
                        _ => "turn completed",
                    });
                }
                // The shared owner sends typed failure details in Done;
                // there is no in-process Error with facts to print later.
                if let Some(detail) = detail {
                    self.note(&detail);
                }
                if live {
                    self.end_turn();
                }
            }
            lh_core::wire::Recorded::Policy(policy)
                if policy.decision != Some(lh_core::policy::Action::Allow) =>
            {
                let call = (self.calls.iter_mut()).find(|call| call.id == policy.tool_call_id);
                if let Some(call) = call {
                    call.why = policy.why;
                }
            }
            lh_core::wire::Recorded::Policy(_)
            | lh_core::wire::Recorded::Settings(_)
            | lh_core::wire::Recorded::Child { .. } => {}
        }
    }
    /// A forward record after completed materialization. Hidden records have
    /// no display rank. Its end is known here; its physical start stays with
    /// the owner until queried, so zero means unknown start.
    pub fn followed_record(&mut self, record: Record, end: u64, now: Moment) {
        if let Some(display) = lh_core::wire::Recorded::from_record(&record) {
            self.followed_at(display, end, 0, now);
        }
        if let Record::Edit { messages, .. } = record {
            for (slot, entry) in messages.into_iter().enumerate() {
                if let lh_core::record::Entry::New(message) = entry
                    && message.role != Role::System
                {
                    let message = lh_core::wire::RecordedMessage::from(&*message).into_owned();
                    self.followed_at(
                        lh_core::wire::Recorded::Message { message },
                        end,
                        slot as u64,
                        now,
                    );
                }
            }
        }
    }
    pub fn followed_display(&mut self, record: lh_core::wire::Recorded, end: u64, now: Moment) {
        self.followed_at(record, end, 0, now);
    }
    fn followed_at(&mut self, record: lh_core::wire::Recorded, end: u64, slot: u64, now: Moment) {
        self.release_text_replay();
        self.text_target = None;
        if self.display.is_some() {
            self.source = Some(Origin {
                index: self.next_display,
                row: 0,
                part: 0,
                source: lh_core::projection::Source {
                    end,
                    slot,
                    ..Default::default()
                },
            });
            self.next_display += 1;
        }
        self.display_record(record, now);
        self.source = None;
    }
    /// The bell and the notification that names the session and `event`,
    /// never the command: notification centers keep what they show, and a
    /// command can hold a secret. The bytes are raw OSC 777; a host that must
    /// wrap them wraps them.
    pub fn notify(&mut self, event: &str) {
        self.notice = Some(event.into());
        self.notification = format!("\x07{}", self.osc(event));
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
        self.live_gen = self.live_gen.wrapping_add(1);
        self.flush();
        self.calls.clear();
        self.streamed = false;
        self.compacting = false;
        self.end_turn();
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

    /// Begin a fragmented owner replay. Totals are authoritative immediately;
    /// materializing tail records must not bill them a second time.
    pub fn seed_begin(&mut self, local: &mut Local, head: &lh_core::Head, program: &Program) {
        self.reset_transcript();
        local.scroll = 0;
        local.anchor = None;
        local.repaint = true;
        self.model_stopped();
        self.banner(local, program);
        self.calls.clear();
        self.seed_head(head);
    }
    /// What a seed's descriptor sets before its records fold, on a fresh
    /// staging canvas as on a reset window.
    pub(crate) fn seed_head(&mut self, head: &lh_core::Head) {
        self.turn = UsageTotal::default();
        self.turn.complete = false;
        self.replaying = true;
        self.display = Some((head.revision, head.first, head.records));
        self.next_display = head.total_records;
        self.seed_totals(head);
    }
    pub fn seed_display(
        &mut self,
        record: lh_core::wire::Recorded,
        head: &lh_core::Head,
        index: u64,
        source: lh_core::projection::Source,
        now: Moment,
    ) {
        self.source = Some(Origin {
            index,
            row: 0,
            part: 0,
            source,
        });
        if let lh_core::wire::Recorded::Message { message } = &record
            && message.role == Role::User
            && message.prompt.is_none()
        {
            self.prompt
                .remember(message.content.as_deref().unwrap_or(""));
        }
        self.display_record(record, now);
        self.source = None;
        self.seed_totals(head);
    }
    fn seed_totals(&mut self, head: &lh_core::Head) {
        self.usage = head.usage.clone();
        self.warming_usage = head.warming.clone();
        self.warm_requests = head.warm_requests;
    }
    pub fn seed_end(&mut self, head: &lh_core::Head, followed: Option<Moment>) {
        if self.before_header {
            self.close_group();
        }
        self.replaying = false;
        if !head.open && followed.is_none() {
            self.unanswered();
        }
        self.seed_totals(head);
        match followed {
            Some(since) => self.running(since),
            None => self.unfollowed(),
        }
        self.before_scan = self.before.map(|origin| BeforeScan {
            revision: head.revision,
            origin,
            first: head.first,
        });
        // A whole log from its first record: rowless records before the
        // first row are in view, not earlier.
        if self.before.is_none() && head.first == 0 && self.dropped == 0 {
            self.done();
        }
        self.prune_text_replay();
    }

    pub fn select(&mut self, local: &mut Local, now: Moment) {
        local.scroll = 0;
        self.pending.clear();
        self.pending_admissions.clear();
        self.queued_count = None;
        self.agents.clear();
        self.warming = warming::Status::default();
        self.warming_usage = UsageTotal::default();
        self.warm_requests = 0;
        self.log_failed = false;
        local.selection = None;
        self.update(Event::Reset, now);
        self.end_turn();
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
        if self
            .asking
            .iter()
            .any(|ask| ask.question.run == question.run && ask.question.id == question.id)
        {
            return;
        }
        let bytes = |q: &Question| {
            q.call.len()
                + q.details.len()
                + q.why.len()
                + q.tool_call_id.len()
                + q.child.as_ref().map_or(0, String::len)
        };
        if self.asking.len() >= lh_core::input::PENDING_LIMIT
            || bytes(&question)
                > lh_core::projection::ASSEMBLY_BYTES
                    .saturating_sub(self.asking.iter().map(|ask| bytes(&ask.question)).sum())
        {
            self.fail(&Error::new("ApprovalLimit"));
            return;
        }
        let label = question
            .child
            .as_deref()
            .map_or(String::new(), |child| format!("child {} · ", safe(child)));
        question.details = format!("{label}{}", question.details);
        question.why = lh_core::text::escape(&question.why, &[]);
        self.asking.push_back(Ask {
            question,
            answering: false,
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
    pub fn show(&mut self, _local: &Local, _now: Moment) {
        self.flush();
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
        // model is doing, and times it from the record's own clock. A turn
        // of this view works on until the view learns it ended, as long as
        // it refuses what needs the session idle.
        let activity = if let Some(status) = &self.status {
            status.phase.label()
        } else if self.calls.iter().any(|call| call.tool == "agent") {
            "agenting"
        } else if !self.calls.is_empty() {
            "tooling"
        } else {
            match self.model_activity {
                Some(ModelActivity::Requested) => "requested",
                Some(ModelActivity::Generating) => "generating",
                None if self.following || self.since.is_some() => self.working(),
                None => return None,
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
        let (row, column, total) = prompt.measure(width);
        let cap = cap.max(1).min(total);
        // Measure first, then render only the chosen window. Scratch holds one
        // row, not every hidden row and its cell map.
        let follow = (row + 1).saturating_sub(cap).min(total - cap);
        let start = follow.saturating_sub(prompt.scroll).min(total - cap);
        let (rows, ..) = layout_range(
            &prompt.text,
            "",
            "",
            width,
            prompt.cursor,
            start..start + cap,
        );
        let shown = rows
            .into_iter()
            .map(|text| Line::raw(Style::Plain, text))
            .collect();
        (shown, row - start, column, start, total)
    }

    /// The status line's tokens, in display order, each with the rank that
    /// says what a narrow line gives up first. A terminal joins them and
    /// clips; a page drops the lowest-ranked ones and shows the rest.
    pub fn status_tokens(&self, pick_open: bool, queued_action: Option<crate::Act>) -> Vec<Token> {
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
            .and_then(|usage| usage.prompt_tokens.checked_add(usage.completion_tokens));
        let context = match (filled, self.meta.compact_at) {
            (Some(filled), Some(limit)) => {
                Some(format!("{}/{} ctx", tokens(filled), tokens(limit)))
            }
            (Some(filled), None) => Some(format!("{} ctx", tokens(filled))),
            (None, _) if self.usage.last.is_some() => Some("unknown ctx".into()),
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
            && (self.usage.priced
                || self.usage.unpriced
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
        if let Some((_, text)) = self.queued_hint(pick_open) {
            parts.push(Token {
                text,
                style: Style::Secondary,
                // Only the router knows which entry can claim this chain.
                action: queued_action,
                rank: 2,
            });
        }
        parts
    }
    pub(crate) fn queued_hint(&self, pick_open: bool) -> Option<(Key, String)> {
        if self.queued_len() == 0 || !self.prompt.text.trim().is_empty() || pick_open {
            return None;
        }
        // Preserve first-press send discovery. A twice-only editing key may
        // change the draft instead of arming, and must not promise a send.
        self.keys
            .hint_with(Bound::PromptSend, "interrupts and sends queued", |entry| {
                !entry.twice
            })
    }
    /// The turn's phase and clock as a page shows it: the token a click
    /// cancels the turn from, as the terminal's phase in its top rule is.
    /// Never given up on a narrow line.
    pub fn phase_token(&self, elapsed: Duration, target: Option<(&str, u64)>) -> Option<Token> {
        let word = self.phase_word()?;
        Some(Token {
            text: format!("{word} {}", duration(elapsed, false)),
            style: Style::Secondary,
            action: target.map(|(incarnation, run)| crate::Act::Cancel {
                incarnation: incarnation.into(),
                run,
            }),
            rank: 0,
        })
    }
    /// The status line in `width` columns: the tokens joined in display
    /// order, the highest rank dropped until they fit.
    pub fn status(&self, width: usize, pick_open: bool) -> Line {
        let mut parts = self.status_tokens(pick_open, None);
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
        let approval_len = approval.len();
        let mut approval_visible = approval
            .first()
            .is_some_and(|line| line.text().starts_with("? "));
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
            .enumerate()
            .map(|(index, line)| {
                // Only the generated key row offers choices. A literal tool
                // call containing a hint's words is never an approval button.
                let hits = if index + 1 == approval_len {
                    answers(&line, asked, &self.keys)
                } else {
                    Vec::new()
                };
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
            add(
                self.status(width, local.pick.is_some() || local.confirm.is_some()),
                Vec::new(),
            );
        }
        // A screen shorter than the frame keeps the prompt's row and gives up
        // the rows above it, then the ones under it.
        if rows.len() > height {
            let drop = (rows.len() - height).min(row);
            approval_visible &= drop <= gap && gap + approval_len <= drop + height;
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
            approval: approval_visible,
        }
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
            (Style::Plain, safe(&program.title)),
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
        let shell = Line(vec![(
            Style::Secondary,
            safe(&format!("shell {}", self.meta.shell)),
        )]);
        [title, Line(session), shell]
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
        let mut parts = vec![(Style::Plain, safe(&program.name))];
        if let Some(name) = &self.meta.name {
            parts.push((Style::Secondary, safe(name)));
        }
        parts.push((Style::Secondary, safe(&self.meta.id)));
        if !self.meta.shell.is_empty() {
            parts.push((
                Style::Secondary,
                safe(&format!("shell {}", self.meta.shell)),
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
        let elapsed = self.turn_elapsed(now).map(Duration::from_millis);
        let width = local.width.clamp(1, 1000);
        let height = local.height.clamp(1, 500);
        local.width = width;
        local.height = height;
        self.banner(local, program);
        local.wrap(self);
        let head_len = local.head_rows.len();
        // The live rows wrap where the body does, so nothing moves when one
        // lands in the transcript.
        local.live(self, now);
        let pinned = self.pinned(local, now, elapsed, height);
        local.question = pinned
            .approval
            .then(|| self.asking.front())
            .flatten()
            .map(|ask| {
                (
                    ask.question.run,
                    ask.question.id,
                    Size {
                        width: width as u16,
                        height: height as u16,
                    },
                )
            });
        let (below, row, column) = (pinned.rows, pinned.row, pinned.column);
        let pinned_len = below.len().min(height);
        let total = head_len + local.row_total + local.live_rows.len();
        // A reader scrolled back keeps the rows being read: what the turn
        // added under them since the last frame moves the offset with it.
        // A new width or a window that moved its rows reflows everything,
        // and nothing is carried over it.
        let layout = (self.body_gen, local.wrap_width);
        if local.scroll > 0 && local.seen.1 == layout {
            local.scroll = (local.scroll + total).saturating_sub(local.seen.0);
        }
        let mut viewport = height.saturating_sub(pinned_len);
        if local.scroll > 0
            && local.seen.1 != layout
            && let Some((id, origin, offset)) = local.anchor
            && let Some(index) = self.body.iter().position(|row| match (row.origin, origin) {
                (Some(at), Some(wanted)) => {
                    at.position() == wanted.position()
                        && (at.index != u64::MAX || at.source == wanted.source)
                }
                _ => row.id == id,
            })
            && let Some(start) = local.starts.get(index)
        {
            // The anchor is the first body row of the viewport. A pinned
            // user row takes the screen's first row, so the anchor stands
            // one row lower and the offset keeps it there.
            let at = head_len + start + offset;
            let pinned = local.sticky.is_some()
                || sticky_at(
                    local.user_screen,
                    total,
                    viewport.saturating_sub(1),
                    total.saturating_sub(viewport + at),
                )
                .is_some();
            local.scroll = (total + usize::from(pinned)).saturating_sub(viewport + at);
        }
        // A fold the reader opened keeps its header where the click found
        // it: the rows the block adds belong under it, not a screen away.
        if let Some((key, screen)) = local.hold.take() {
            let applies = local.seen.1.1 == layout.1 && self.body_gen != local.seen.1.0;
            if applies {
                if let Some((index, _)) = self
                    .body
                    .iter()
                    .enumerate()
                    .find(|(_, row)| self.folds.get(&row.id) == Some(&key))
                    && let Some(start) = local.starts.get(index)
                {
                    local.scroll = (total + screen).saturating_sub(viewport + head_len + start);
                }
            } else if self.detail_query().is_some() {
                local.hold = Some((key, screen));
            }
        }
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
        local.seen = (total, layout);
        local.anchor = from.checked_sub(head_len).and_then(|at| {
            let index = local
                .starts
                .iter()
                .enumerate()
                .filter(|(_, start)| **start <= at)
                .max_by_key(|(index, start)| (**start, *index))
                .map(|(index, _)| index)?;
            let row = self.body.get(index)?;
            Some((row.id, row.origin, at.saturating_sub(local.starts[index])))
        });
        let body_from = from.saturating_sub(head_len).min(local.row_total);
        let body_end = (from + viewport)
            .saturating_sub(head_len)
            .min(local.row_total);
        local.rows = local.cache.visible(&self.body, body_from..body_end);
        local.row_base = body_from;
        let body = |index: usize| -> Option<&Line> {
            if index < head_len {
                return local.head_rows.get(index);
            }
            let at = index - head_len;
            if at >= local.row_total {
                return local.live_rows.get(at - local.row_total);
            }
            if Some(index) == local.user_screen {
                return local.user_line.as_ref();
            }
            local.rows.get(at.checked_sub(local.row_base)?)
        };
        let width = usize::from(width as u16).max(1);
        let height = usize::from(height as u16).max(1);
        let mut rows = Vec::with_capacity(height);
        if let Some(index) = sticky {
            let line = body(index).cloned().unwrap_or_else(|| Line(Vec::new()));
            rows.push(line);
        }
        // The pinned row takes the viewport's spare row: the rows under it
        // are the viewport's own, from `from` to the newest.
        for offset in 0..viewport.min(total.saturating_sub(from)) {
            let Some(line) = body(from + offset) else {
                continue;
            };
            rows.push(line.clone());
        }
        let under = height.saturating_sub(pinned_len);
        // A short transcript leaves blank rows between its last row and the
        // pinned block; the canvas writes that gap as part of the frame.
        let gap = under.saturating_sub(rows.len());
        for _ in 0..gap {
            rows.push(Line(Vec::new()));
        }
        rows.extend(below);
        let cursor =
            (row < pinned_len).then_some((under + row, column.min(width.saturating_sub(1))));
        Frame {
            size: Size {
                width: width as u16,
                height: height as u16,
            },
            rows,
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
    /// The body lines the last frame drew: rows `row_base..` of `row_total`.
    pub rows: Vec<Line>,
    /// Only the visible projection is cached between frames, not another copy
    /// of the full row window. Coordinates/starts remain in the complete grid.
    pub row_base: usize,
    pub row_total: usize,
    /// Incremental logical-document layout; only viewport lines are retained.
    pub cache: grid::Cache,
    pub head_key: Option<(Vec<Line>, usize)>,
    pub live_key: Option<(u64, usize, u64, Option<u64>, bool)>,
    pub live_rows: Vec<Line>,
    /// The live rows the running block's header takes, a click on which
    /// folds or opens it.
    pub live_header: std::ops::Range<usize>,
    /// Exact question and dimensions included in the last assembled frame.
    pub question: Option<(u64, u64, Size)>,
    pub user_line: Option<Line>,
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
    /// The exact flushed approval paired with the first press. A new question
    /// or presentation epoch cannot inherit that press, even after repaint.
    pub armed_approval: Option<crate::view::Presentation>,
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
    /// Last visible logical row and its wrapped offset, independent of hit-id rebases.
    pub anchor: Option<(u64, Option<Origin>, usize)>,
    /// A fold header the reader clicked, its block's key and the screen row
    /// it must keep once the reshaped block lands.
    pub hold: Option<(String, usize)>,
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
        if self
            .head_key
            .as_ref()
            .is_none_or(|(head, held)| *held != width || *head != self.head)
        {
            self.head_rows = self.head.iter().flat_map(|line| line.wrap(width)).collect();
            self.head_key = Some((self.head.clone(), width));
        }
        if width != self.wrap_width
            || self.wrap_base != core.body_gen
            || self.wrapped != core.body.len()
        {
            self.cache.sync(&core.body, width);
            self.row_total = self.cache.total();
            self.starts = self.cache.starts().to_vec();
            self.ids = core.body.iter().map(|row| row.id).collect();
            self.user_line = core
                .user_row
                .and_then(|index| self.starts.get(index))
                .and_then(|start| self.cache.visible(&core.body, *start..start + 1).pop());
        }
        self.wrapped = core.body.len();
        self.wrap_width = width;
        self.wrap_base = core.body_gen;
        self.user_screen = core
            .user_row
            .and_then(|index| self.starts.get(index))
            .map(|start| start + self.head_rows.len());
    }
    fn live(&mut self, core: &Core, now: Moment) {
        let tick = if core.calls.is_empty() {
            0
        } else {
            now.millis() / SPIN.as_millis() as u64
        };
        let key = (
            core.live_gen,
            self.limit(),
            tick,
            core.asking.front().map(|ask| ask.question.id),
            core.detached,
        );
        if self.live_key != Some(key) {
            let tail = core.tail(now);
            self.live_rows = grid::rows(&tail, self.limit());
            self.live_header = match tail.iter().position(|row| row.id == LIVE_HEADER) {
                Some(at) => {
                    grid::rows(&tail[..at], self.limit()).len()
                        ..grid::rows(&tail[..=at], self.limit()).len()
                }
                None => 0..0,
            };
            self.live_key = Some(key);
        }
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
        if index >= self.row_total {
            let live = index - self.row_total;
            return self.live_header.contains(&live).then_some(LIVE_HEADER);
        }
        let body = self
            .starts
            .iter()
            .enumerate()
            .filter(|(_, start)| **start <= index)
            .max_by_key(|(at, start)| (**start, *at))
            .map(|(at, _)| at)?;
        self.ids.get(body).copied()
    }
    /// Autowrap is disabled while painting, so every screen column is usable.
    pub fn limit(&self) -> usize {
        self.width.max(1)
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
mod window_tests {
    use super::*;
    use lh_core::projection::Source;
    use lh_core::wire::{Recorded, RecordedMessage};
    fn head(records: u64) -> lh_core::Head {
        lh_core::Head {
            end: 9000,
            records,
            total_records: records,
            revision: [7, 11],
            ..Default::default()
        }
    }
    fn msg(role: Role, text: String) -> Record {
        Record::Message {
            input: None,
            message: Message::text(role, text),
        }
    }
    fn wired(message: &Message) -> Recorded {
        Recorded::Message {
            message: RecordedMessage::from(message).into_owned(),
        }
    }
    fn literal() -> (Record, Vec<String>) {
        let rows: Vec<_> = (0..40)
            .map(|n| format!("{n:02} {}", "word ".repeat(5)))
            .collect();
        (msg(Role::User, rows.join("\n")), rows)
    }
    fn source() -> Source {
        Source {
            start: 37,
            end: 9000,
            slot: 2,
        }
    }
    fn at(index: u64, row: u64, part: u64) -> Origin {
        Origin {
            index,
            row,
            part,
            source: source(),
        }
    }
    /// A core of `window` bytes (zero: the native default) whose seed began.
    fn begun(window: usize, head: &lh_core::Head) -> Core {
        let mut core = Core::new(Meta::default(), window);
        core.seed_begin(&mut Local::default(), head, &Program::default());
        core
    }
    fn seed(core: &mut Core, record: Record, head: &lh_core::Head) {
        core.seed_display(
            Recorded::from_record(&record).unwrap(),
            head,
            0,
            source(),
            Moment::default(),
        );
    }
    fn seeded(window: usize, head: &lh_core::Head, record: Record) -> Core {
        let mut core = begun(window, head);
        seed(&mut core, record, head);
        core.seed_end(head, None);
        core
    }
    /// Imports `record` before the current seam until its first part, checking
    /// every resident window on the way.
    fn walk_older(
        core: &mut Core,
        record: &Record,
        head: &lh_core::Head,
        older: usize,
        mut check: impl FnMut(&Core),
    ) {
        let mut previous = u64::MAX;
        loop {
            check(core);
            let seam = core.origin().unwrap();
            assert!(seam.part < previous);
            previous = seam.part;
            if seam.part == 0 {
                return;
            }
            let mut chunk = begun(older, head);
            chunk.seed_before(seam);
            seed(&mut chunk, record.clone(), head);
            chunk.seed_end(head, None);
            assert_eq!(chunk.body.last().unwrap().part.end, seam.part);
            core.prepend(chunk, 0);
        }
    }
    fn scan_metadata() -> [Recorded; 2] {
        use lh_core::wire::RecordedSettings;
        [
            Recorded::Settings(RecordedSettings {
                name: None,
                profile: "test".into(),
                effort: None,
            }),
            Recorded::Started { at_ms: 1 },
        ]
    }
    fn scan_prompt(text: &str) -> Recorded {
        Recorded::from_record(&msg(Role::User, text.into())).unwrap()
    }
    fn scan_display(core: &mut Core, head: &lh_core::Head, records: &[Recorded]) {
        for (offset, record) in records.iter().enumerate() {
            let index = head.first + offset as u64;
            core.seed_display(record.clone(), head, index, source(), Moment::default());
        }
    }
    /// A chunk seeded before `seam` of `owner` from `records`, then ended.
    fn scanned_before(
        owner: &Core,
        seam: Origin,
        head: &lh_core::Head,
        records: &[Recorded],
    ) -> Core {
        let mut older = begun(0, head);
        older.before_context(owner, seam);
        scan_display(&mut older, head, records);
        older.seed_end(head, None);
        older
    }
    fn texts(core: &Core) -> Vec<String> {
        core.window().iter().map(Row::text).collect()
    }
    fn shell_call(text: &str) -> Message {
        let mut message = Message::text(Role::Assistant, text.into());
        message.tool_calls.push(conversation::Call::shell(
            "call-1".into(),
            r#"{"command":"printf safe"}"#.into(),
        ));
        message
    }
    #[test]
    fn indexed_assistant_keeps_outer_ordinals_setup_and_tool_call_bookkeeping() {
        let mut head = head(2);
        head.open = true;
        let record = wired(&shell_call("首 **太**\n标题\n===\n```rs\n原 **样**\n```"));
        let mut ordinary = begun(4096, &head);
        let mut indexed = begun(4096, &head);
        indexed.text_target = Some(at(1, 2, 0));
        for core in [&mut ordinary, &mut indexed] {
            core.seed_display(
                scan_prompt("question"),
                &head,
                0,
                source(),
                Moment::default(),
            );
            core.seed_display(record.clone(), &head, 1, source(), Moment::default());
            core.seed_end(&head, None);
            assert_eq!(core.calls.len(), 1);
            assert_eq!(core.calls[0].id, "call-1");
            assert_eq!(core.calls[0].command, "printf safe");
            assert!(!core.recording && !core.streamed && !core.begun && !core.blank);
            assert_eq!(core.stream_style, Style::Plain);
        }
        assert!(ordinary.text_replay.is_none());
        let replay = indexed.text_replay.as_ref().unwrap();
        assert_eq!(replay.entrance, Some(Spacing::User));
        assert_eq!(
            ordinary.body, indexed.body,
            "all logical ordinals, spacing, styles and links agree"
        );
        assert!(
            indexed
                .body
                .iter()
                .filter_map(|row| row.origin)
                .any(|at| at.index == 1 && at.row == 4)
        );
        assert_eq!(
            indexed.row_metadata_bytes(),
            indexed.body_metadata + indexed.body.unused_bytes() + replay.metadata_bytes()
        );
        assert!(indexed.row_metadata_bytes() <= WINDOW_METADATA);
    }
    #[test]
    fn call_context_and_header_seams_keep_the_semantic_fallback() {
        let head = head(4);
        let mut result = conversation::ToolResult::new(conversation::Status::Exited);
        result.exit_code = Some(0);
        let records = [
            scan_prompt("U"),
            wired(&shell_call("")),
            wired(&Message::tool("call-1".into(), result, String::new())),
            wired(&Message::text(Role::Assistant, "first\nsecond".into())),
        ];
        let mut core = begun(4096, &head);
        core.text_target = Some(at(3, 1, 0));
        scan_display(&mut core, &head, &records);
        core.seed_end(&head, None);
        assert!(
            core.text_replay.is_none(),
            "the preceding call group forbids indexing"
        );
        assert_eq!(texts(&core), ["U", "", " ▸ 1 call", "", "first", "second"]);
        let header = core.body.iter().find(|row| core.is_header(row.id)).unwrap();
        let origin = header.origin.unwrap();
        let before = lh_core::Head {
            records: 3,
            open: true,
            ..head
        };
        let mut older = begun(4096, &before);
        older.before_context(&core, origin);
        assert!(older.before_header);
        assert!(
            older.text_target.is_none(),
            "a header seam needs semantic context"
        );
        scan_display(&mut older, &before, &records[..3]);
        older.seed_end(&before, None);
        assert!(
            older.group.is_none(),
            "the header's call group must be finalized"
        );
        assert!(older.text_replay.is_none());
        assert!(
            !older
                .body
                .iter()
                .any(|row| matches!(row.kind, RowKind::Call { .. }))
        );
    }
    #[test]
    fn giant_canonical_rows_keep_the_normal_fallback_instead_of_a_useless_index() {
        let head = head(1);
        let mut core = begun(1024, &head);
        core.text_target = Some(at(0, 0, 7));
        let literal = "é".repeat(40_000);
        seed(&mut core, msg(Role::Assistant, literal.clone()), &head);
        core.seed_end(&head, None);
        assert!(core.text_replay.is_none());
        assert_eq!(core.text_metadata, 0);
        assert!(core.body_bytes <= 1024);
        for row in core.window() {
            assert_eq!(
                row.text(),
                literal[row.part.start as usize..row.part.end as usize]
            );
        }
    }

    #[test]
    fn completed_invisible_prefix_exhausts_at_the_literal_first_prompt() {
        let [settings, started] = scan_metadata();
        let records = [settings, started, scan_prompt("FIRST PROMPT")];
        let head = head(3);
        // The window begins at the prompt: its invisible prefix is older.
        let latest = lh_core::Head {
            first: 2,
            ..head.clone()
        };
        let mut core = begun(0, &latest);
        scan_display(&mut core, &latest, &records[2..]);
        core.seed_end(&latest, None);
        let seam = core.origin().unwrap();
        assert_eq!(seam.position(), (2, 0, 0));
        assert_eq!(core.before_index(seam), 3);
        let rows = core.body.clone();

        // A descriptor and an unfinished replay are not completed coverage.
        let mut partial = begun(0, &head);
        partial.before_context(&core, seam);
        scan_display(&mut partial, &head, &records[..1]);
        core.prepend(partial, 0);
        assert!(!core.exhausted);
        assert_eq!(core.before_index(seam), 3);

        let older = scanned_before(&core, seam, &head, &records);
        assert!(older.body.is_empty());
        core.prepend(older, 0);
        assert_eq!(core.origin(), Some(seam));
        assert_eq!(core.body, rows);
        assert_eq!(core.window()[0].text(), "FIRST PROMPT");
        for _ in 0..3 {
            assert!(core.exhausted, "native readback must stop at this frontier");
            assert_eq!(core.before_index(seam), 0);
        }
        core.reset_transcript();
        assert!(!core.exhausted);
        assert_eq!(core.before_index(seam), 3);
    }
    #[test]
    fn an_empty_interior_advances_without_hiding_an_earlier_visible_source() {
        let [settings, started] = scan_metadata();
        let records = [
            scan_prompt("EARLIER PROMPT"),
            settings,
            started,
            scan_prompt("FIRST PROMPT"),
        ];
        let latest = lh_core::Head {
            first: 3,
            ..head(4)
        };
        let mut core = begun(0, &latest);
        scan_display(&mut core, &latest, &records[3..]);
        core.seed_end(&latest, None);
        let seam = core.origin().unwrap();
        let interior = lh_core::Head {
            first: 1,
            ..latest.clone()
        };
        let older = scanned_before(&core, seam, &interior, &records[1..]);
        assert!(older.body.is_empty());
        core.prepend(older, 0);
        assert_eq!(core.origin(), Some(seam));
        assert!(!core.exhausted);
        assert_eq!(core.before_index(seam), 1);

        // Completion belongs to the captured revision and full source seam.
        core.display = Some(([7, 12], 1, 4));
        assert_eq!(core.before_index(seam), 4);
        core.display = Some((latest.revision, 1, 4));
        let mut changed = seam;
        changed.source.slot += 1;
        assert_eq!(core.before_index(changed), 4);
        assert_eq!(core.before_index(seam), 1);

        let preceding = lh_core::Head {
            first: 0,
            records: 1,
            ..latest
        };
        let older = scanned_before(&core, seam, &preceding, &records[..1]);
        core.prepend(older, 0);
        assert_eq!(core.origin().unwrap().position(), (0, 0, 0));
        assert_eq!(texts(&core), ["EARLIER PROMPT", "FIRST PROMPT"]);
    }
    #[test]
    fn a_zero_scan_frontier_cannot_skip_an_evicted_prefix_of_the_same_record() {
        let [settings, started] = scan_metadata();
        let records = [settings, started, scan_prompt(&"é".repeat(512))];
        let head = head(3);
        let mut core = begun(97, &head);
        scan_display(&mut core, &head, &records);
        core.seed_end(&head, None);
        let seam = core.origin().unwrap();
        assert_eq!((seam.index, seam.row), (2, 0));
        assert!(seam.part > 0);
        let mut older = begun(47, &head);
        older.before_context(&core, seam);
        scan_display(&mut older, &head, &records);
        older.seed_end(&head, None);
        core.prepend(older, 0);
        let preceding = core.origin().unwrap();
        assert!(preceding.part > 0 && preceding.part < seam.part);
        assert_eq!((preceding.index, preceding.row), (2, 0));
        assert!(!core.exhausted);
        assert_eq!(core.before_index(preceding), 3);
        assert!(core.body_bytes <= 97);
        assert_eq!(core.window()[0].text(), "é".repeat(20));
    }
    #[test]
    fn one_giant_utf8_row_reloads_every_exact_seam_without_a_resident_exemption() {
        let literal = "é中🙂x".repeat(701);
        let record = msg(Role::User, literal.clone());
        let head = head(1);
        let mut core = seeded(97, &head, record.clone());
        let mut seen = BTreeMap::new();
        walk_older(&mut core, &record, &head, 47, |core| {
            assert!(core.body_bytes <= 97);
            for row in &core.body {
                let at = row.origin.unwrap();
                assert_eq!(
                    (at.index, at.row, at.part, at.source),
                    (0, 0, row.part.start, source())
                );
                assert_eq!(row.part.total, literal.len() as u64);
                assert_eq!(
                    row.text(),
                    literal[row.part.start as usize..row.part.end as usize]
                );
                for (offset, ch) in row.text().char_indices() {
                    seen.insert(row.part.start as usize + offset, ch);
                }
            }
        });
        assert_eq!(seen.into_values().collect::<String>(), literal);
        assert!(core.detached);
        assert!(core.earlier().is_none());
    }
    #[test]
    fn giant_table_cells_keep_columns_styles_links_and_lossless_utf8_source_seams() {
        let first = "é中🙂".repeat(41);
        let second = "second literal cell";
        let record = msg(
            Role::Assistant,
            format!("| **{first}** | [{second}](https://cell.test/literal) |"),
        );
        let head = head(1);
        let mut core = seeded(79, &head, record.clone());
        let mut chars = BTreeMap::new();
        walk_older(&mut core, &record, &head, 39, |core| {
            assert!(core.body_bytes <= 79);
            for row in &core.body {
                assert!(row.line.0.is_empty(), "no duplicate giant raw table");
                assert_eq!(row.origin.unwrap().row, 0);
                let RowKind::Table { cells, .. } = &row.kind else {
                    panic!("table identity lost");
                };
                for cell in cells {
                    if cell.column == 0 {
                        assert!(cell.line.0.iter().all(|(style, _)| *style == Style::Bold));
                    }
                    for (offset, ch) in cell.line.text().char_indices() {
                        chars.insert((cell.column, cell.offset + offset), ch);
                    }
                    for link in &cell.links {
                        assert!(link.href.is_empty());
                        assert_eq!(link.target, Some(0));
                        assert_eq!(
                            Core::resolve_link(record.clone(), 0, Some(cell.column), 0).as_deref(),
                            Some("https://cell.test/literal")
                        );
                    }
                }
            }
        });
        let text = |column| {
            let cells = chars.iter().filter(|((c, _), _)| *c == column);
            cells.map(|(_, ch)| ch).collect::<String>()
        };
        assert_eq!(text(0), first);
        assert_eq!(text(1), format!("{second} (https://cell.test/literal)"));
    }
    #[test]
    fn giant_destinations_and_markdown_kind_text_do_not_hide_whole_string_allocations() {
        let href = format!("https://literal.test/{}", "é".repeat(70_000));
        let record = msg(Role::Assistant, format!("[literal label]({href})"));
        let head = head(1);
        let core = seeded(0, &head, record.clone());
        assert!(core.body.len() > 1);
        let mut spans = core.body.iter().flat_map(|row| &row.line.0);
        assert!(spans.all(|(_, text)| text.capacity() <= 65_536));
        let links: Vec<_> = core.body.iter().flat_map(|row| &row.links).collect();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, Some(0));
        assert_eq!(links[0].href.capacity(), 0);
        assert_eq!(Core::resolve_link(record, 0, None, 0), Some(href));
        let tag = "x".repeat(130_000);
        let core = seeded(97, &head, msg(Role::Assistant, format!("```{tag}")));
        assert!(core.body_bytes <= 97);
        assert!(
            core.body.iter().all(
                |row| matches!(&row.kind, RowKind::FenceOpen { lang } if *lang == (3..130_003))
            )
        );
        assert_eq!(core.origin().unwrap().row, 0);
        assert!(core.origin().unwrap().part > 0);
        let marker = "7".repeat(130_000);
        let core = seeded(
            97,
            &head,
            msg(Role::Assistant, format!("{marker}. literal item")),
        );
        assert!(core.body_bytes <= 97);
        assert!(core.body.iter().all(|row| matches!(&row.kind, RowKind::List { marker, ordered: true, .. } if marker.capacity() == 0)));
        assert!(core.body.last().unwrap().text().ends_with("literal item"));
    }
    #[test]
    fn default_window_is_four_mib_even_for_one_oversized_row_and_projection_caches_only_visible_text()
     {
        let literal = "é".repeat(2 * 1024 * 1024 + 65_536);
        let head = head(1);
        let mut core = Core::default();
        let mut local = Local {
            width: 80,
            height: 12,
            ..Default::default()
        };
        core.seed_begin(&mut local, &head, &Program::default());
        seed(&mut core, msg(Role::User, literal.clone()), &head);
        core.seed_end(&head, None);
        assert_eq!(core.budget(), 4 * 1024 * 1024);
        assert!(core.body_bytes <= 4 * 1024 * 1024);
        assert!(core.origin().unwrap().part > 0);
        assert_eq!(core.body.last().unwrap().part.end, literal.len() as u64);
        let frame = core.frame(&mut local, Moment::default(), &Program::default());
        assert!(local.rows.len() <= 12);
        assert!(local.row_total > local.rows.len());
        let again = core.frame(&mut local, Moment::default(), &Program::default());
        assert_eq!(
            frame.rows, again.rows,
            "visible-cache coordinates stay global"
        );
    }
    #[test]
    fn repeated_older_movement_is_one_bounded_interval_and_reaches_the_literal_first_prompt() {
        let (record, literal) = literal();
        let head = head(1);
        let mut core = seeded(160, &head, record.clone());
        let mut seen = BTreeMap::new();
        let mut previous = 40;
        loop {
            assert!(core.body_bytes <= 160);
            assert_eq!(
                core.body_bytes,
                core.body.iter().map(Row::bytes).sum::<usize>()
            );
            assert_eq!(core.window().len(), core.body.len());
            for row in &core.body {
                if let Some(at) = row.origin {
                    assert_eq!(at.source, source());
                    assert_eq!(row.text(), literal[at.row as usize]);
                    seen.insert(at.row, row.text());
                }
            }
            let at = core.origin().unwrap();
            assert!(
                at.row < previous,
                "each movement makes literal source progress"
            );
            previous = at.row;
            if at.row == 0 {
                break;
            }
            let rows = if at.row == 1 { "row" } else { "rows" };
            assert_eq!(
                core.earlier().unwrap().text(),
                format!("{} earlier {rows} in this record outside this view", at.row)
            );
            let mut older = begun(80, &head);
            older.seed_before(at);
            seed(&mut older, record.clone(), &head);
            older.seed_end(&head, None);
            assert!(
                older
                    .body
                    .iter()
                    .filter_map(|row| row.origin)
                    .all(|at| at.row < previous)
            );
            core.prepend(older, 0);
        }
        assert_eq!(seen.into_values().collect::<Vec<_>>(), literal);
        assert!(core.earlier().is_none());
        assert!(
            core.detached,
            "the newer edge was evicted, not retained elsewhere"
        );
        let rows = core.body.clone();
        let content = "future stream must not bridge a missing suffix".into();
        core.update(Event::Text { content }, Moment::default());
        core.record_event(Record::done(&Ok(Outcome::Completed), 3), Moment::default());
        assert_eq!(core.body, rows);
        assert!(core.tail(Moment::default()).is_empty());
        // Latest is a real owner seed, not scroll=0 over an evicted tail.
        core.seed_begin(&mut Local::default(), &head, &Program::default());
        seed(&mut core, record, &head);
        core.seed_end(&head, None);
        assert!(!core.detached);
        assert_eq!(
            core.body.last().unwrap().text(),
            literal.last().unwrap().as_str()
        );
    }
    #[test]
    fn directional_import_keeps_the_visible_source_anchor_across_hit_id_rebase() {
        let (record, _) = literal();
        let head = head(1);
        let mut core = Core::new(Meta::default(), 400);
        let mut local = Local {
            width: 40,
            height: 10,
            ..Default::default()
        };
        core.seed_begin(&mut local, &head, &Program::default());
        seed(&mut core, record.clone(), &head);
        core.seed_end(&head, None);
        core.frame(&mut local, Moment::default(), &Program::default());
        local.scroll = local.scroll_max.saturating_sub(local.head_rows.len());
        core.frame(&mut local, Moment::default(), &Program::default());
        let (_, anchor, offset) = local.anchor.expect("logical body anchor");
        let mut older = begun(120, &head);
        older.seed_before(core.origin().unwrap());
        seed(&mut older, record, &head);
        core.prepend(older, 0);
        core.frame(&mut local, Moment::default(), &Program::default());
        let (_, restored, restored_offset) = local.anchor.unwrap();
        assert_eq!(restored.unwrap().position(), anchor.unwrap().position());
        assert_eq!(restored_offset, offset);
    }
    #[test]
    fn tiny_and_empty_rows_are_metadata_bounded_too() {
        let head = head(1);
        let mut core = begun(0, &head);
        seed(&mut core, msg(Role::User, "\n".repeat(20_000)), &head);
        assert_eq!(core.body.len(), 8192);
        assert_eq!(core.origin().unwrap().row, 11_809);
        assert_eq!(core.body.last().unwrap().origin.unwrap().row, 20_000);
    }
    #[test]
    fn completed_live_message_has_canonical_record_order_and_real_source_ranks() {
        let head = head(0);
        let mut core = begun(0, &head);
        core.seed_end(&head, None);
        let content = "answer first\nanswer last";
        core.update(
            Event::Text {
                content: content.into(),
            },
            Moment::default(),
        );
        let attempt = lh_core::record::Attempt {
            ms: 1000,
            output_ms: Some([0, 1000]),
            ..Default::default()
        };
        core.followed_record(Record::Attempt(attempt), 9100, Moment::default());
        core.followed_record(
            msg(Role::Assistant, content.into()),
            9200,
            Moment::default(),
        );
        let answer: Vec<_> = core
            .body
            .iter()
            .filter(|row| row.text().starts_with("answer "))
            .collect();
        assert_eq!(answer.len(), 2);
        assert_eq!(answer[0].origin.unwrap().position(), (1, 0, 0));
        assert_eq!(answer[1].origin.unwrap().position(), (1, 1, 0));
        assert_eq!(answer[1].origin.unwrap().source.end, 9200);
        assert!(
            !core
                .body
                .iter()
                .any(|row| row.origin.is_some_and(|at| at.index == u64::MAX))
        );
    }
    #[test]
    fn canonical_multiline_origins_and_refill_seams_are_literal() {
        let head = lh_core::Head {
            first: 7,
            ..head(8)
        };
        let record = msg(Role::Assistant, "one\ntwo\nend".into());
        let mut core = begun(0, &head);
        core.seed_display(
            Recorded::from_record(&record).unwrap(),
            &head,
            7,
            source(),
            Moment::default(),
        );
        core.seed_end(&head, None);
        assert!(
            core.source.is_none(),
            "the outer seed binder releases the source"
        );
        let check = |core: &Core, expected: &[(&str, u64, u64, u64)]| {
            assert!(core.source.is_none());
            assert_eq!(core.body.len(), expected.len());
            for (row, &(literal, ordinal, start, end)) in core.body.iter().zip(expected) {
                assert_eq!(row.text(), literal);
                assert_eq!(row.origin, Some(at(7, ordinal, start)));
                assert_eq!(
                    (row.part.start, row.part.end, row.part.total),
                    (start, end, 3)
                );
            }
        };
        check(
            &core,
            &[("one", 0, 0, 3), ("two", 1, 0, 3), ("end", 2, 0, 3)],
        );
        let seam = at(7, 1, 1);
        for (before, expected) in [
            (true, &[("one", 0, 0, 3), ("t", 1, 0, 1)][..]),
            (false, &[("wo", 1, 1, 3), ("end", 2, 0, 3)][..]),
        ] {
            let mut refill = begun(0, &head);
            if before {
                refill.before_context(&core, seam);
            } else {
                refill.seed_after(&core, seam);
            }
            refill.seed_display(
                Recorded::from_record(&record).unwrap(),
                &head,
                7,
                source(),
                Moment::default(),
            );
            refill.seed_end(&head, None);
            check(&refill, expected);
        }
    }
    #[test]
    fn canonical_chunked_pending_rows_keep_source_through_style_flush_and_limit() {
        let head = head(8);
        let mut core = begun(0, &head);
        let origin = at(7, 0, 0);
        let row = |row| Some(Origin { row, ..origin });
        // Hold the same canonical source scope across several raw input chunks.
        core.source = Some(origin);
        core.stream(Style::Plain, "one\nt");
        assert!(
            core.body.is_empty(),
            "Markdown still holds its first pending row"
        );
        assert_eq!(core.source, Some(origin));
        core.stream(Style::Plain, "wo\nend\n");
        assert_eq!(core.body.len(), 2);
        assert_eq!(core.source, row(2));
        core.stream(Style::Secondary, "tail");
        assert_eq!(core.body.len(), 3, "the style change flushes pending end");
        assert_eq!(core.source, row(3));
        core.flush();
        assert_eq!(core.source, row(4));
        assert!(!core.live_stream);
        assert_eq!(
            core.stream_rows, 0,
            "canonical rows never advance the live cursor"
        );
        assert_eq!(core.body.len(), 4);
        let plain = Style::Plain;
        let expected = [
            ("one", plain),
            ("two", plain),
            ("end", plain),
            ("tail", Style::Secondary),
        ];
        for (index, (line, (literal, style))) in core.body.iter().zip(expected).enumerate() {
            assert_eq!(line.line.0, [(style, literal.to_string())]);
            assert_eq!(line.origin, row(index as u64));
        }
        core.stream(Style::Plain, &"x".repeat(conversation::TEXT_LIMIT + 1));
        assert_eq!(core.message, "ProjectionLimit");
        assert_eq!(core.source, row(4));
        assert_eq!(core.body.len(), 4);
        assert!(core.stream.is_empty());
        assert!(core.stream.capacity() <= conversation::TEXT_LIMIT);
    }
    #[test]
    fn dense_completed_lines_reuse_bounded_scratch_and_keep_literal_sources() {
        const LINE: &str = "dense literal é😀";
        const FINAL: &str = "FINAL literal é😀";
        const LINES: usize = 1024;
        assert_eq!(LINE.len(), FINAL.len());
        let mut core = Core {
            display: Some(([7, 11], 0, 1)),
            next_display: 1,
            ..Core::default()
        };
        core.prompt.set("draft é kept".into());
        core.prompt.cursor = 8;
        let live = lh_core::projection::LivePosition {
            run: 2,
            start: 37,
            end: 101,
        };
        let content = LINE.into();
        core.followed_live(Event::Text { content }, 9000, live, Moment::default());
        let allocation = core.stream.as_ptr();
        let capacity = core.stream.capacity();
        assert!(capacity >= LINE.len());
        assert!(capacity <= conversation::TEXT_LIMIT);
        let same = |core: &Core| {
            assert_eq!(core.stream.as_ptr(), allocation);
            assert_eq!(core.stream.capacity(), capacity);
        };
        for index in 0..LINES {
            core.stream(Style::Plain, "\n");
            // Observe the empty completed-line scratch: allocator address reuse
            // after dropping/reallocating a String cannot satisfy this oracle.
            assert!(core.stream.is_empty());
            same(&core);
            core.stream(Style::Plain, if index + 1 == LINES { FINAL } else { LINE });
            same(&core);
            assert!(core.blocks.retained_bytes() <= conversation::TEXT_LIMIT);
        }
        core.flush();
        assert!(core.stream.is_empty());
        same(&core);
        assert_eq!(core.stream_rows, LINES as u64 + 1);
        assert_eq!(core.body.len(), LINES + 1);
        // Independent literal row/source oracle; no second row vector or parser.
        for (index, row) in core.body.iter().enumerate() {
            let literal = if index == LINES { FINAL } else { LINE };
            assert_eq!(row.kind, RowKind::Paragraph);
            assert_eq!(row.space, Spacing::Text);
            assert_eq!(row.line.0, [(Style::Plain, literal.to_string())]);
            assert_eq!(row.origin, Some(at(u64::MAX, index as u64, 0)));
            let len = literal.len() as u64;
            assert_eq!(
                (row.part.start, row.part.end, row.part.total),
                (0, len, len)
            );
        }
        assert_eq!(core.prompt.text, "draft é kept");
        assert_eq!(core.prompt.cursor, 8);
    }
    #[test]
    fn live_input_uses_the_existing_decoder_allowance_without_clipping_a_lawful_prefix() {
        let mut core = Core::default();
        let literal = "é".repeat(conversation::TEXT_LIMIT / 2);
        core.stream(Style::Plain, &literal);
        assert_eq!(core.stream, literal);
        let visible: Vec<_> = core.body.iter().map(Row::text).collect();
        core.stream(Style::Plain, "invalid extra delta");
        assert_eq!(
            core.body.iter().map(Row::text).collect::<Vec<_>>(),
            visible,
            "refused input must not remove the accepted live preview"
        );
        assert_eq!(core.stream, literal);
        assert_eq!(core.message, "ResponseLimit");
        core.update(Event::Reset, Moment::default());
        core.stream(Style::Plain, "new attempt");
        assert_eq!(core.stream, "new attempt");
    }
    #[test]
    fn canonical_completion_needs_no_retained_duplicate_of_live_text() {
        let mut core = Core::default();
        let content = "é\n".repeat(40_000);
        core.update(Event::Text { content }, Moment::default());
        assert!(core.body_bytes <= core.budget());
        assert!(core.blocks.retained_bytes() + core.stream.capacity() <= conversation::TEXT_LIMIT);
        let end = "literal canonical end";
        core.record_event(msg(Role::Assistant, end.into()), Moment::default());
        assert_eq!(core.body.last().unwrap().text(), end);
        assert_eq!(core.body.iter().filter(|row| row.text() == end).count(), 1);
    }
}

#[cfg(test)]
impl Core {
    /// `records` as an owner's whole log, seeded through the begin, display
    /// and end a host drives. The blocks this core opened stay open.
    pub(crate) fn seed_log(&mut self, local: &mut Local, records: &[Record]) {
        let count = records.len() as u64;
        let head = lh_core::Head {
            records: count,
            total_records: count,
            ..Default::default()
        };
        let opened = std::mem::take(&mut self.opened);
        self.seed_begin(local, &head, &Program::default());
        self.opened = opened;
        for (index, record) in records.iter().enumerate() {
            if let Some(record) = lh_core::wire::Recorded::from_record(record) {
                let (index, now) = (index as u64, Moment::default());
                self.seed_display(record, &head, index, Default::default(), now);
            }
        }
        self.seed_end(&head, None);
    }
    /// The rows `records` build on a canvas with this core's budget and
    /// opened blocks: what a page of them joins.
    pub(crate) fn folded(&self, records: &[Record]) -> Core {
        let mut canvas = Core::new(self.meta.clone(), self.budget());
        canvas.opened = self.opened.clone();
        canvas.seed_log(&mut Local::default(), records);
        canvas
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Msg;
    use lh_core::authority::{Receipt, Returned};
    use lh_core::conversation::{Call as ToolCall, Status, ToolResult};
    use lh_core::event::AuthorityEvent;
    use lh_core::projection::{self, LiveLine, LivePosition};

    fn usage(json: serde_json::Value) -> Option<lh_core::usage::Usage> {
        Some(lh_core::usage::Usage::parse(&json).unwrap())
    }
    fn warm() -> lh_core::record::Warm {
        lh_core::record::Warm {
            at_ms: 20,
            phase: warming::Phase::Idle,
            source: 10,
            exchange: lh_core::record::Attempt {
                attempt: 1,
                http_status: 200,
                usage: usage(serde_json::json!({
                    "prompt_tokens": 100_000,
                    "completion_tokens": 1,
                    "prompt_tokens_details": {"cached_tokens": 100_000},
                    "cost": 0.25,
                })),
                cost_usd_estimate: Some(0.5),
                body_sha256: "0123456789abcdef".into(),
                ..lh_core::record::Attempt::default()
            },
        }
    }
    fn msg(message: Message) -> Record {
        Record::Message {
            input: None,
            message,
        }
    }
    fn says(text: &str) -> Record {
        msg(Message::text(Role::Assistant, text.into()))
    }
    fn call(id: &str, arguments: String) -> Record {
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls.push(ToolCall::shell(id.into(), arguments));
        msg(call)
    }
    fn tool(id: &str, result: ToolResult, output: &str) -> Record {
        msg(Message::tool(id.into(), result, output.into()))
    }
    fn texts(core: &Core) -> Vec<String> {
        core.body.iter().map(Row::text).collect()
    }
    fn plain(text: &str) -> Line {
        Line::raw(Style::Plain, text.into())
    }
    fn program() -> Program {
        Program {
            name: std::borrow::Cow::Borrowed("lh"),
            ..Program::default()
        }
    }
    fn local(width: usize, height: usize) -> Local {
        Local {
            width,
            height,
            ..Local::default()
        }
    }
    fn delivery_view() -> crate::View {
        let mut view = crate::View::sample();
        view.apply(AuthorityEvent::Control {
            incarnation: "literal".into(),
            run: Some(7),
            seen: 99,
        });
        view
    }
    fn receipt(input: u64, client: &str, id: u64) -> Receipt {
        Receipt {
            input,
            client: client.into(),
            id,
        }
    }
    fn deliver(view: &mut crate::View, entries: Vec<Returned>) {
        let event = AuthorityEvent::Delivery {
            incarnation: "literal".into(),
            recipient: "recipient".into(),
            generation: 9,
            entries,
        };
        let ack = view.step(Msg::Authority { event }).ui.delivery_ack.unwrap();
        let ack = (
            ack.incarnation.as_str(),
            ack.recipient.as_str(),
            ack.generation,
        );
        assert_eq!(ack, ("literal", "recipient", 9));
    }
    fn delta(at: u64, content: String) -> LiveLine {
        let kind = lh_core::live::Chunk::Text;
        let live = lh_core::live::Kind::Delta {
            kind,
            content,
            elapsed_ms: None,
        };
        LiveLine { at, live }
    }
    /// A core of `window` bytes that follows `line` as its live display.
    fn following(
        window: usize,
        revision: [u64; 2],
        line: &LiveLine,
        position: LivePosition,
    ) -> Core {
        let mut core = Core::new(Default::default(), window);
        core.display = Some((revision, 0, 1));
        core.next_display = 1;
        let event = line.live.clone().event();
        core.followed_live(event, line.at, position, Moment::default());
        core
    }
    fn fragment(
        line: &LiveLine,
        revision: [u64; 2],
        index: u64,
        source: (u64, u64, u64),
        offset: u64,
    ) -> projection::Reply {
        let (start, end, slot) = source;
        let source = projection::Source { start, end, slot };
        let part = projection::fragment(line, revision, index, source, offset);
        projection::Reply::Fragment(part.unwrap())
    }
    fn stale(reply: &projection::Reply) -> projection::Reply {
        let projection::Reply::Fragment(part) = reply else {
            unreachable!()
        };
        let mut stale = part.clone();
        stale.revision = [8, 9];
        projection::Reply::Fragment(stale)
    }

    #[test]
    fn done_note_keeps_price_independent_of_exact_token_completeness() {
        let priced = |prompt: u64, completion: u64| {
            usage(serde_json::json!({
                "prompt_tokens": prompt, "completion_tokens": completion, "cost": 0.25,
            }))
        };
        let unpriced = usage(serde_json::json!({"prompt_tokens": 3, "completion_tokens": 4}));
        let cost = "1.2s · $0.50";
        let tokens = "1.2s · 6 in, 8 out";
        for (usages, complete, shown, hidden) in [
            ([priced(u64::MAX, 0), priced(1, 0)], false, cost, "1.2s"),
            ([priced(0, u64::MAX), priced(0, 1)], false, cost, "1.2s"),
            ([priced(3, 4), None], false, "1.2s · ≥ $0.25", "1.2s"),
            ([unpriced, None], false, "1.2s", "1.2s"),
            ([None, None], false, "1.2s", "1.2s"),
            ([unpriced, unpriced], true, tokens, tokens),
            (
                [priced(1, 2), priced(2, 2)],
                true,
                "1.2s · 3 in, 4 out · $0.50",
                "1.2s · 3 in, 4 out",
            ),
        ] {
            for visible in [true, false] {
                let mut core = Core::default();
                core.meta.cost = visible;
                let started = Record::Started {
                    inputs: Vec::new(),
                    at_ms: 0,
                };
                core.record_event(started, Moment::default());
                for usage in usages {
                    let mut attempt = warm().exchange;
                    attempt.usage = usage;
                    attempt.cost_usd_estimate = None;
                    core.record_event(Record::Attempt(attempt), Moment::default());
                }
                assert_eq!(core.turn.complete, complete);
                core.record_event(
                    Record::done(&Ok(Outcome::Completed), 1200),
                    Moment::default(),
                );
                assert_eq!(texts(&core), [if visible { shown } else { hidden }]);
            }
        }
    }

    #[test]
    fn empty_delivery_notice_has_no_history_claim_and_keeps_fenced_warning() {
        for fenced in [false, true] {
            let mut view = delivery_view();
            let (receipt, survivor) = (receipt(11, "origin", 201), receipt(12, "origin", 202));
            view.core.admitted(String::new(), receipt.clone(), 100);
            view.core
                .admitted("keep queued".into(), survivor.clone(), 101);
            let entry = Returned {
                receipt: receipt.clone(),
                text: String::new(),
                fenced,
                sequence: 9,
            };
            deliver(&mut view, vec![entry]);
            assert_eq!(view.recovered, [receipt]);
            assert_eq!(view.core.pending, ["keep queued"]);
            assert_eq!(view.core.pending_admissions, [(survivor, 101)]);
            assert_eq!((&*view.core.prompt.text, view.core.prompt.cursor), ("", 0));
            assert_eq!(
                texts(&view.core),
                [if fenced {
                    "may have been processed; spend may have occurred; check before resending"
                } else {
                    "not processed"
                }]
            );
            assert!(!view.core.prompt.key(Key::new(Code::Up)).unwrap());
        }
    }

    #[test]
    fn mixed_delivery_keeps_first_completion_receipts_duplicate_history_and_ack() {
        let mut view = delivery_view();
        let entries: Vec<_> = [(1, "", false), (2, "same", false), (3, "same", true)]
            .into_iter()
            .map(|(input, text, fenced)| Returned {
                receipt: receipt(input, "origin", 100 + input),
                text: text.into(),
                fenced,
                sequence: 9,
            })
            .collect();
        for entry in &entries {
            let at = 100 + entry.receipt.input;
            view.core
                .admitted(entry.text.clone(), entry.receipt.clone(), at);
        }
        let survivor = receipt(4, "other", 104);
        view.core
            .admitted("keep queued".into(), survivor.clone(), 104);
        for _ in 0..2 {
            deliver(&mut view, entries.clone());
            let receipts: Vec<_> = entries.iter().map(|entry| entry.receipt.clone()).collect();
            assert_eq!(view.recovered, receipts);
            assert_eq!(view.core.pending, ["keep queued"]);
            assert_eq!(view.core.pending_admissions, [(survivor.clone(), 104)]);
            assert_eq!((&*view.core.prompt.text, view.core.prompt.cursor), ("", 0));
            assert_eq!(
                texts(&view.core),
                [
                    "not processed",
                    "not processed; recovered prompt is in Up history",
                    "may have been processed; spend may have occurred; check before resending",
                ]
            );
        }
        for _ in 0..2 {
            assert!(view.core.prompt.key(Key::new(Code::Up)).unwrap());
            assert_eq!(view.core.prompt.text, "same");
        }
        assert!(!view.core.prompt.key(Key::new(Code::Up)).unwrap());
    }

    #[test]
    fn cached_share_uses_wide_intermediates_and_preserves_rounding() {
        for (prompt, cached, expected) in [
            (u64::MAX, u64::MAX, Some("100% cached")),
            (u64::MAX, u64::MAX - 1, Some("100% cached")),
            (u64::MAX, u64::MAX / 2, Some("50% cached")),
            (1000, 700, Some("70% cached")),
            (3, 2, Some("67% cached")),
            (8, 1, Some("13% cached")),
            (1, 0, None),
            (0, 0, None),
        ] {
            let mut core = Core::default();
            let usage = usage(serde_json::json!({
                "prompt_tokens": prompt,
                "completion_tokens": 0,
                "prompt_tokens_details": {"cached_tokens": cached},
            }));
            core.turn.add(usage, None);
            assert!(core.turn.complete);
            core.end(Some(Outcome::Completed), None, 1200);
            let line = core.body.last().unwrap().text();
            match expected {
                Some(expected) => assert!(line.ends_with(expected), "{line}"),
                None => assert!(!line.contains("cached"), "{line}"),
            }
        }
    }

    #[test]
    fn prompt_viewport_retains_only_its_cap_at_newline_and_narrow_word_limits() {
        let mut core = Core::default();
        core.prompt.set("\n".repeat(262_144));
        assert_eq!(core.prompt.measure(80), (262_144, 0, 262_145));
        let check = |core: &mut Core, width, cap, scroll, expected| {
            core.prompt.scroll = scroll;
            let (rows, row, column, above, total) = core.prompt_rows(width, cap);
            assert_eq!((row, column, above, total), expected);
            rows.iter().map(Line::text).collect::<Vec<_>>()
        };
        let rows = check(&mut core, 80, 3, 0, (2, 0, 262_142, 262_145));
        assert_eq!(rows, ["", "", ""]);
        assert_eq!(
            check(&mut core, 80, 3, 5, (7, 0, 262_137, 262_145)).len(),
            3
        );
        assert_eq!(core.prompt.cursor, 262_144);
        core.prompt.cursor = 1;
        assert_eq!(check(&mut core, 80, 3, 0, (1, 0, 0, 262_145)).len(), 3);

        core.prompt.set("x".repeat(262_144));
        assert_eq!(
            check(&mut core, 1, 3, 0, (2, 1, 262_141, 262_144)),
            ["x"; 3]
        );
        core.prompt.set(String::new());
        assert_eq!(check(&mut core, 0, 0, 0, (0, 0, 0, 1)), [""]);
    }

    #[test]
    fn prompt_viewport_matches_full_layout_for_carets_caps_and_scroll_offsets() {
        for text in ["", "a\n\nb\n", "ab    cd", "e\u{301}\t中\n👩🏽\u{200d}💻x"] {
            let mut core = Core::default();
            core.prompt.set(text.into());
            for width in [0, 1, 3, 80] {
                for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                    core.prompt.cursor = at;
                    let (full, caret, column) = layout(text, "", "", width, at);
                    for cap in 0..=full.len() + 1 {
                        for scroll in 0..=full.len() + 1 {
                            core.prompt.scroll = scroll;
                            let (shown, row, col, above, total) = core.prompt_rows(width, cap);
                            let cap = cap.max(1);
                            let start = if full.len() <= cap {
                                0
                            } else {
                                (caret + 1)
                                    .saturating_sub(cap)
                                    .min(full.len() - cap)
                                    .saturating_sub(scroll)
                                    .min(full.len() - cap)
                            };
                            assert_eq!(
                                (row, col, above, total),
                                (caret - start, column, start, full.len())
                            );
                            assert_eq!(
                                shown.iter().map(Line::text).collect::<Vec<_>>(),
                                full[start..(start + cap).min(full.len())]
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn overflowing_context_is_unknown_without_hiding_known_cost() {
        for (prompt, completion, overflow) in [
            (0, 0, false),
            (u64::MAX, 0, false),
            (u64::MAX, 1, true),
            (1, u64::MAX, true),
            (u64::MAX, u64::MAX, true),
        ] {
            let mut core = Core::default();
            core.meta.cost = true;
            let usage = usage(serde_json::json!({
                "prompt_tokens": prompt, "completion_tokens": completion, "cost": 0.5,
            }));
            core.usage.add(usage, None);
            for compact_at in [None, Some(32_000)] {
                core.meta.compact_at = compact_at;
                let status = core.status_tokens(false, None);
                let has = |text: &str| status.iter().any(|token| token.text == text);
                assert!(has("$0.50"));
                assert_eq!(has("unknown ctx"), overflow);
                let contexts = status.iter().filter(|token| token.text.ends_with(" ctx"));
                assert_eq!(contexts.count(), 1);
            }
        }
    }

    #[test]
    fn uneven_live_deltas_cannot_overallocate_the_raw_lookahead_allowance() {
        let mut core = Core::new(Default::default(), 0);
        for _ in 0..13 {
            core.stream(Style::Plain, &"é".repeat(37_500));
            assert!(core.stream.capacity() <= conversation::TEXT_LIMIT);
            assert!(core.body_bytes <= WINDOW_BYTES);
        }
        assert_eq!(core.stream.len(), 975_000);
    }
    #[test]
    fn warming_is_billed_once_without_changing_inference_or_live_output() {
        let mut core = Core::default();
        core.meta.cost = true;
        let usage = usage(serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 3, "cost": 0.5,
        }));
        core.usage.add(usage, None);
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
        assert_eq!(core.stream, "still generating");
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
        let head = lh_core::Head {
            records: 1,
            total_records: 1,
            usage: inference.clone(),
            warming: total.clone(),
            warm_requests: 2,
            ..Default::default()
        };
        let mut core = Core::default();
        let mut local = Local::default();
        for _ in 0..2 {
            core.seed_begin(&mut local, &head, &Program::default());
            let warm = lh_core::wire::Recorded::from_record(&tail[0]).unwrap();
            core.seed_display(warm, &head, 0, Default::default(), Moment::default());
            core.seed_end(&head, None);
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
        let mine = Line::raw(Style::User, "mine".into());
        core.block_row(Spacing::User, RowKind::User, mine);
        // `row` leaves no spacing behind it, so the next block opens at once.
        assert_eq!(texts(&core), ["one", "two", "mine"]);
        // Two blocks of unlike spacing are set apart.
        let ours = Line::new(Style::Plain, "ours");
        core.block_row(Spacing::Text, RowKind::Paragraph, ours);
        assert_eq!(texts(&core), ["one", "two", "mine", "", "ours"]);
    }

    #[test]
    fn staged_transcript_rebases_hit_ids_and_generations_without_changing_rows() {
        let mut previous = Core::default();
        previous.row(plain("old"));
        let old_id = previous.body[0].id;
        let mut prepared = Core::default();
        let kind = RowKind::Call {
            tool: CallTool::Shell,
            status: CallStatus::Done,
            artifact: Some("new-artifact".into()),
        };
        prepared.append(kind, Line::raw(Style::Secondary, "$ new".into()));
        prepared.rebase(&previous);
        let id = prepared.body[0].id;
        assert_ne!(id, old_id);
        assert_eq!(prepared.window_first, id);
        assert_ne!(prepared.generation, previous.generation);
        assert!(matches!(prepared.row_click(old_id), Action::None));
        assert!(matches!(prepared.row_click(id), Action::View(path) if path == "new-artifact"));
        assert_eq!(prepared.body[0].text(), "$ new");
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
        let first = core.body.first().unwrap().id;
        assert_eq!(
            core.window_first, first,
            "the window starts at what it holds"
        );
        let notes = texts(&core)
            .iter()
            .filter(|text| text.ends_with("left this view"))
            .count();
        assert_eq!(notes, 0, "no row of the window says it");
        let note = core.earlier().expect("one note at the window's top").text();
        assert_eq!(
            note,
            format!("{} earlier rows left this view", core.dropped)
        );
        let oldest = texts(&core).iter().any(|text| text.starts_with("000 "));
        assert!(!oldest, "the oldest row left");
    }

    /// A chunk of plain paragraph rows, as a fold makes them.
    fn chunk(rows: &[&str]) -> Core {
        let body = rows
            .iter()
            .map(|text| Row::new(0, RowKind::Paragraph, plain(text)));
        Core {
            body: body.collect::<Vec<_>>().into(),
            ..Core::default()
        }
    }

    #[test]
    fn read_back_rows_join_the_same_window_with_one_blank() {
        let mut core = Core::default();
        core.row(plain("new"));
        assert_eq!(core.window_first, 0);
        core.prepend(chunk(&["a0", ""]), 20);
        assert_eq!(
            texts(&core),
            ["a0", "", "new"],
            "one blank row joins the chunks"
        );
        let first = core.body[0].id;
        assert_eq!(
            core.window_first, first,
            "the one window starts at the imported rows"
        );
        assert_eq!(core.body.len(), 3);
        assert_eq!(
            core.window().len(),
            3,
            "page and terminal own the same rows"
        );
        assert_eq!(core.window()[0].text(), "a0");
        assert_eq!(core.start(), 20);
        core.retract(12);
        assert_eq!(core.start(), 12);
        core.done();
        assert!(core.exhausted);
    }

    #[test]
    fn imported_headers_keep_distinct_targets_after_either_block_is_toggled() {
        let mut records = Vec::new();
        for (id, artifact, exit) in [("old-one", "tool-1.bin", 0), ("old-two", "tool-2.bin", 1)] {
            // A finished call row's target is the file its call saved.
            let arguments = serde_json::json!({"command": "same", "store": artifact});
            records.push(call(id, arguments.to_string()));
            let result = ToolResult {
                artifact: Some(artifact.into()),
                exit_code: Some(exit),
                ..ToolResult::new(Status::Exited)
            };
            records.push(tool(id, result, "exit"));
            records.push(says("answer"));
        }
        let mut core = Core::default();
        core.row(Line::new(Style::Plain, "newest"));
        let mut chunk = core.folded(&records);
        // A seam spacer's placeholder id cannot steal a real header target.
        let placeholder = *chunk.folds.keys().next().unwrap();
        let spacer = Row::new(placeholder, RowKind::Paragraph, Line(Vec::new()));
        chunk.body.splice(0..0, vec![spacer]);
        let headers = chunk.body.iter().filter(|r| r.text() == " ▸ 1 call");
        assert_eq!(headers.count(), 2);
        // Equal-looking headers still retain distinct targets and failure attention.
        assert!(chunk.body.iter().any(|r| matches!(
            r.kind,
            RowKind::Call {
                status: CallStatus::Attention,
                artifact: None,
                ..
            }
        )));
        core.prepend(chunk, 77);
        core.display = Some(([0, 0], 0, records.len() as u64));
        let header = |core: &Core, id: &str, exact: bool| {
            let mut folds = core.folds.iter();
            let found =
                folds.find(|(_, key)| key.starts_with(id) && (!exact || key.len() == id.len()));
            found.map(|(id, _)| *id).unwrap()
        };
        for (id, artifact) in [("0:0", "tool-1.bin"), ("3:0", "tool-2.bin")] {
            let spacing = core.last;
            assert_eq!(core.row_click(header(&core, id, false)), Action::Relay);
            detail_tests::refill(&mut core, &records);
            assert_eq!(
                core.last, spacing,
                "an archived click cannot change the live join"
            );
            let row = core.body.iter().find(|row| {
                matches!(&row.kind, RowKind::Call { artifact: Some(path), .. } if path == artifact)
            });
            assert_eq!(
                core.row_click(row.unwrap().id),
                Action::View(artifact.into())
            );
            assert_eq!(
                core.window().iter().map(Row::text).collect::<Vec<_>>(),
                texts(&core),
                "terminal and page must project the same imported rows"
            );
        }
        // Re-keying the suffix while toggling one block must not retire the other.
        for id in ["0:0", "3:0"] {
            assert_eq!(core.row_click(header(&core, id, true)), Action::Relay);
            detail_tests::refill(&mut core, &records);
        }
        let artifact = |row: &Row| {
            matches!(
                &row.kind,
                RowKind::Call {
                    artifact: Some(_),
                    ..
                }
            )
        };
        assert!(!core.body.iter().any(artifact));
        assert!(core.body.iter().any(|row| row.space == Spacing::Call));
    }

    #[test]
    fn eviction_releases_only_retired_header_targets_and_replay_clears_the_cursor() {
        let mut core = Core {
            first_start: 123,
            exhausted: true,
            ..Core::default()
        };
        core.reset_transcript();
        assert_eq!(core.start(), 0);
        assert!(!core.exhausted);
        let records = [
            call("old", r#"{"command":"run"}"#.into()),
            tool("old", ToolResult::new(Status::Exited), ""),
            says("done"),
        ];
        for record in records {
            core.record_event(record, Moment::default());
        }
        assert_eq!(core.groups.len(), 1);
        assert_eq!(core.folds.len(), 1);
        core.window = 32;
        core.row(Line::new(Style::Plain, "12345678901234567890123456789012"));
        assert!(
            core.groups.is_empty(),
            "an evicted header retains no detached details"
        );
        assert!(core.folds.is_empty());
    }

    #[test]
    fn importing_old_rows_and_toggling_a_header_keep_the_active_group_anchor() {
        let mut core = Core::default();
        core.row(Line::new(Style::Plain, "prefix"));
        core.record_event(
            call("active", r#"{"command":"new"}"#.into()),
            Moment::default(),
        );
        let done = tool("active", ToolResult::new(Status::Exited), "");
        core.record_event(done, Moment::default());
        let old = core.folded(&[
            says("older"),
            call("archive", r#"{"command":"archive"}"#.into()),
            tool("archive", ToolResult::new(Status::Exited), ""),
            says("old answer"),
        ]);
        core.prepend(old, 1);
        core.display = Some(([0, 0], 0, 4));
        let archived = core.body.iter().find(|row| row.text() == " ▸ 1 call");
        assert_eq!(core.row_click(archived.unwrap().id), Action::Relay);
        core.record_event(says("answer"), Moment::default());
        let text = texts(&core);
        assert_eq!(text.first().unwrap(), "older");
        assert!(
            text.iter().any(|line| line == "prefix"),
            "closing the live block cannot truncate preceding content"
        );
        assert!(text.iter().any(|line| line == " ▸ 1 call"));
        assert_eq!(text.last().unwrap(), "answer");
    }

    #[test]
    fn row_budget_charges_owned_capacity_including_links_and_table_cells() {
        let cells = vec![
            Line::new(Style::Plain, "bc").into(),
            Line::new(Style::Plain, "d").into(),
        ];
        let row = Row {
            id: 0,
            origin: None,
            part: Default::default(),
            space: Spacing::Text,
            kind: RowKind::Table {
                header: true,
                cells,
            },
            line: Line::new(Style::Plain, "a"),
            links: vec![crate::line::Link {
                start: 0,
                end: 1,
                href: "https://x.test".into(),
                target: None,
            }],
        };
        let RowKind::Table { cells, .. } = &row.kind else {
            unreachable!()
        };
        let actual = row.line.0[0].1.capacity()
            + cells[0].line.0[0].1.capacity()
            + cells[1].line.0[0].1.capacity()
            + row.links[0].href.capacity();
        assert_eq!(row.bytes(), actual);
        assert!(actual >= 18);
    }

    #[test]
    fn two_chunks_meet_with_one_blank_row() {
        // A chunk that ends blank gives its own blank row up, so the join
        // keeps one, never two; a fold that ended blank and a row that opens
        // one keep one blank between them.
        for (rows, older, expected) in [
            (&["", "a0"][..], &["q0"][..], &["q0", "", "a0"][..]),
            (&["", "a0"], &["q0", ""], &["q0", "", "a0"]),
            (&["", "", "a0"], &["q0", ""], &["q0", "", "", "a0"]),
        ] {
            let mut core = Core::default();
            for text in rows {
                core.block_row(Spacing::Text, RowKind::Paragraph, plain(text));
            }
            core.prepend(chunk(older), 20);
            assert_eq!(texts(&core), expected);
        }
    }

    #[test]
    fn a_live_row_wraps_where_the_body_does() {
        let mut core = Core::default();
        let text = "the quick brown fox jumps over the lazy dog and keeps going";
        core.stream(Style::Plain, text);
        let mut local = local(20, 12);
        let limit = local.limit();
        let frame = core.frame(&mut local, Moment::default(), &program());
        let live: Vec<String> = (frame.rows.iter())
            .map(Line::text)
            .filter(|text| text.contains(' ') || text.contains("going"))
            .collect();
        assert!(live.len() > 1, "the live text wraps: {live:?}");
        for text in &live {
            let columns = crate::width::columns(text);
            assert!(
                columns <= limit,
                "{text:?} is wider than the body's {limit}"
            );
        }
    }

    #[test]
    fn a_click_resolves_to_the_body_row_the_frame_drew() {
        // Two banner rows, then body rows 10, 11 (two screen rows) and 12,
        // and one live row under them.
        let mut local = Local {
            head_rows: vec![Line(Vec::new()); 2],
            row_total: 4,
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

    #[test]
    fn a_pinned_user_row_leaves_the_newest_row_on_screen() {
        let mut core = Core::default();
        core.user("mine");
        for n in 0..30 {
            core.row(Line::raw(Style::Plain, format!("row {n}")));
        }
        let mut local = local(40, 12);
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
            scroll: 6,
            ..local(40, 12)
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
    fn a_scrolled_reader_keeps_the_rows_it_reads_across_streamed_rows() {
        let mut core = Core::default();
        core.user("mine");
        for n in 0..30 {
            core.row(Line::raw(Style::Plain, format!("row {n}")));
        }
        let mut local = Local {
            scroll: 6,
            ..local(40, 12)
        };
        let first = core.frame(&mut local, Moment::default(), &program());
        assert!(local.sticky.is_some(), "the user row is pinned");
        let before: Vec<String> = first.rows.iter().map(Line::text).collect();
        // A streamed row clears and re-adds its preview, changing the body's
        // generation without adding a row above the reader's place.
        core.stream(Style::Plain, "a reply that goes on");
        core.frame(&mut local, Moment::default(), &program());
        core.stream(Style::Plain, " and on\nand another line");
        let second = core.frame(&mut local, Moment::default(), &program());
        let after: Vec<String> = second.rows.iter().map(Line::text).collect();
        assert_eq!(after, before, "the rows being read stay put");
    }

    #[test]
    fn narrow_rules_and_status_lines_fit_and_keep_auto() {
        let mut core = Core::default();
        for width in 1..12 {
            let rule = core.bottom_rule_counted(width, 5, false).text();
            assert_eq!(crate::width::columns(&rule), width, "{rule:?}");
        }
        // The profile's words do not fit beside auto: they go, and it stays.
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
        core.record_event(says("a\nb\nc"), Moment::default());
        assert_eq!(texts(&core), ["a", "b", "c"]);
    }

    #[test]
    fn a_click_without_a_drag_selects_nothing() {
        let mut local = Local::default();
        let at = |column, code| Mouse {
            code,
            column,
            row: 3,
        };
        local.hold(&at(4, Code::Click));
        assert!(local.released().is_none(), "a click copies nothing");
        local.hold(&at(4, Code::Click));
        local.drag(&at(9, Code::Drag));
        assert!(local.released().is_some(), "a drag still copies");
    }

    #[test]
    fn a_click_answers_from_the_row_it_lands_on() {
        let pinned = Pinned {
            approval: false,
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
    #[test]
    fn frozen_replacement_revokes_source_even_without_a_live_parser() {
        for canonical in [false, true] {
            for parser_retained in [false, true] {
                let mut core = Core {
                    display: Some(([7, 9], 0, 1)),
                    ..Default::default()
                };
                core.user("canonical prompt");
                let content = "provisional é中\n".into();
                let position = LivePosition {
                    run: 3,
                    start: 0,
                    end: 123,
                };
                core.followed_live(Event::Text { content }, 101, position, Moment::default());
                assert!(core.live_source.is_some());
                assert_eq!(core.live_spacing, Some(Spacing::User));
                core.freeze_window();
                // Source invalidation must not depend on retaining a transient
                // parser alongside the frozen materialized interval.
                if !parser_retained {
                    core.blocks = Blocks::default();
                    core.stream.clear();
                    core.live_stream = false;
                }
                core.prompt.set("draft é中 kept".into());
                core.prompt.cursor = 8;
                let rows = core.body.clone();
                if canonical {
                    let message = Message::text(Role::Assistant, "canonical replacement".into());
                    let record = Record::Message {
                        input: None,
                        message,
                    };
                    core.record_event(record, Moment::default());
                } else {
                    core.update(Event::Dropped, Moment::default());
                }
                assert_eq!(core.live_source, None);
                assert_eq!(core.live_spacing, None);
                assert_eq!(core.body, rows, "frozen rows and hit ids must remain");
                assert!(core.detached);
                assert_eq!(core.prompt.text, "draft é中 kept");
                assert_eq!(core.prompt.cursor, 8);
            }
        }
    }

    #[test]
    fn uncommitted_giant_live_prefix_is_lossless_bounded_and_refills_from_checked_source() {
        let mut core = Core::new(Default::default(), 0);
        core.display = Some(([7, 9], 0, 1));
        core.next_display = 1;
        let mut lines = Vec::new();
        let mut start = 0;
        for _ in 0..16 {
            let line = delta(101, "\u{1}".repeat(65_536));
            let end = start + serde_json::to_vec(&line).unwrap().len() as u64 + 1;
            let position = LivePosition { run: 3, start, end };
            let event = line.live.clone().event();
            core.followed_live(event, 101, position, Moment::default());
            lines.push((position, line));
            start = end;
            assert!(core.body_bytes <= WINDOW_BYTES);
            assert!(core.row_metadata_bytes() <= WINDOW_METADATA);
            assert!(core.body.len() <= WINDOW_ROWS);
        }
        assert_eq!(core.stream.len(), conversation::TEXT_LIMIT);
        let seam = core.origin().unwrap();
        assert_eq!(seam.index, u64::MAX);
        assert_eq!(seam.row, 0);
        assert!(seam.part > 0, "no giant unfinished-row exemption");
        let source = core.live_before_source(seam).unwrap();
        let mut view = crate::View::sample();
        view.core = core;
        assert!(view.page(false, false).unwrap());
        while let Some(projection::Read::Live {
            source: read,
            index,
            offset,
        }) = view.need()
        {
            assert_eq!(read, source);
            let (position, line) = lines.iter().find(|(at, _)| at.start == index).unwrap();
            let range = (position.start, position.end, 3);
            let part = fragment(line, source.revision, index, range, offset);
            if offset == 0 {
                let replay = view.page.as_mut().unwrap();
                assert!(replay.give(stale(&part), Moment::default()).is_err());
                assert!(matches!(
                    view.need(),
                    Some(projection::Read::Live { index: at, offset: 0, .. }) if at == index
                ));
            }
            view.give(None, part).unwrap();
        }
        let core = &view.core;
        assert_eq!(core.origin().unwrap().position(), (u64::MAX, 0, 0));
        let retained: String = core.body.iter().map(|row| row.line.text()).collect();
        assert!(retained.len() > 2 * 1024 * 1024);
        let literal = "\\u{1}".repeat(conversation::TEXT_LIMIT);
        assert!(literal.starts_with(&retained));
        assert!(core.detached);
        assert!(core.body_bytes <= WINDOW_BYTES);
        assert!(core.row_metadata_bytes() <= WINDOW_METADATA);
    }

    #[test]
    fn live_refill_walks_both_directions_without_missing_or_duplicating_utf8() {
        let literal = "\\u{1}é中".repeat(2048);
        let line = delta(101, "\u{1}é中".repeat(2048));
        let end = serde_json::to_vec(&line).unwrap().len() as u64 + 1;
        let position = LivePosition {
            run: 3,
            start: 0,
            end,
        };
        let mut view = crate::View::sample();
        view.core = following(4096, [7, 9], &line, position);
        // Whether the page imported rows: a Latest request imports none.
        let refill = |view: &mut crate::View, newer| {
            let generation = view.core.generation;
            assert!(view.page(newer, true).unwrap());
            while let Some(projection::Read::Live {
                source,
                index,
                offset,
            }) = view.need()
            {
                let part = fragment(&line, source.revision, index, (0, end, 3), offset);
                view.give(None, part).unwrap();
            }
            view.core.generation != generation
        };
        let core = &mut view;
        let mut moves = 0;
        while core.origin().unwrap().part != 0 {
            let before = core.origin().unwrap().position();
            assert!(refill(&mut *core, false));
            assert!(core.origin().unwrap().position() < before);
            assert!(core.body_bytes <= 4096);
            moves += 1;
            assert!(moves < 32);
        }
        let mut captured: String = core.body.iter().map(Row::text).collect();
        assert!(literal.starts_with(&captured));
        moves = 0;
        while core.newer_origin().unwrap().row == 0 {
            let seam = core.newer_origin().unwrap();
            assert_eq!(captured.len() as u64, seam.part);
            assert!(refill(&mut *core, true));
            let newer = core.body.iter().filter(|row| row.part.start >= seam.part);
            captured.extend(newer.map(Row::text));
            assert!(literal.starts_with(&captured));
            assert!(core.newer_origin().unwrap().position() > seam.position());
            assert!(core.body_bytes <= 4096);
            moves += 1;
            assert!(moves < 32);
        }
        assert_eq!(captured, literal);
        let held = texts(&core.core);
        assert!(
            !refill(&mut *core, true),
            "the captured live end requests Latest"
        );
        assert_eq!(texts(&core.core), held);
        assert!(core.detached);
    }

    #[test]
    fn forward_refill_walks_exact_giant_row_seams_without_skipping_to_latest() {
        let text = format!("FIRST {} LAST", "é中".repeat(2_000));
        let record = says(&text);
        let head = lh_core::Head {
            revision: [4, 6],
            records: 1,
            total_records: 1,
            ..Default::default()
        };
        let mut core = Core::new(Default::default(), 1024);
        core.display = Some((head.revision, 0, 1));
        core.detached = true;
        let mut captured = String::new();
        let mut through = Origin {
            index: 0,
            row: 0,
            part: 0,
            source: Default::default(),
        };
        let mut previous = 0;
        loop {
            let mut next = Core::new(Default::default(), 512);
            next.seed_begin(&mut Local::default(), &head, &Program::default());
            next.seed_after(&core, through);
            let source = Default::default();
            next.seed_display(
                lh_core::wire::Recorded::from_record(&record).unwrap(),
                &head,
                0,
                source,
                Moment::default(),
            );
            next.seed_end(&head, None);
            captured.extend(next.body.iter().map(|row| row.line.text()));
            core.append_refill(next);
            assert!(core.body_bytes <= 1024);
            through = core.newer_origin().unwrap();
            assert!(through.part > previous || through.row > 0);
            let end = if through.row > 0 {
                text.len()
            } else {
                through.part as usize
            };
            assert_eq!(captured.len(), end);
            if end == text.len() {
                break;
            }
            assert!(!core.body.iter().any(|row| row.line.text().contains("LAST")));
            previous = end as u64;
        }
        assert_eq!(captured, text);
    }
    #[test]
    fn provisional_giant_table_link_resolves_from_live_source_without_a_retained_href() {
        let href = format!("https://fixture.test/{}", "q".repeat(90_000));
        let line = delta(73, format!("|[名]({href})|z|\n"));
        let position = LivePosition {
            run: 6,
            start: 0,
            end: 100_000,
        };
        let core = following(0, [2, 8], &line, position);
        let links: Vec<_> = core
            .body
            .iter()
            .flat_map(|row| match &row.kind {
                RowKind::Table { cells, .. } => cells.iter().flat_map(|cell| &cell.links).collect(),
                _ => Vec::new(),
            })
            .collect();
        assert!(!links.is_empty());
        assert!(
            links
                .iter()
                .all(|link| link.href.is_empty() && link.target == Some(0))
        );
        let source = core.live_source().unwrap();
        let mut replay = crate::replay::Replay::link(source, 0, Some(0), 0).unwrap();
        while let Some(projection::Read::Live { index, offset, .. }) = replay.need() {
            let part = fragment(
                &line,
                source.revision,
                index,
                (0, source.through, 6),
                offset,
            );
            replay.give(part, Moment::default()).unwrap();
        }
        assert_eq!(replay.finish_link().unwrap(), href);
    }

    #[test]
    fn measured_live_done_alone_decides_completion_attention_and_outcome() {
        for (result, label) in [
            (Ok(Outcome::Completed), "turn completed"),
            (Ok(Outcome::ApprovalRequired), "approval required"),
            (Err(Error::new("Cancelled")), "turn cancelled"),
            (Err(Error::new("LiteralFailure")), "turn failed"),
        ] {
            for ms in [9_999, 10_000] {
                let meta = Meta {
                    notify: true,
                    ..Meta::default()
                };
                let mut core = Core::new(meta, WINDOW_BYTES);
                core.record_event(Record::done(&result, ms), Moment::default());
                let noticed = (ms >= 10_000).then_some(label);
                assert_eq!(core.take_notice().as_deref(), noticed);
                assert_eq!(core.take_notification().contains(label), ms >= 10_000);
                core.finished(&result);
                assert!(
                    core.take_notification().is_empty(),
                    "finalization never rings again"
                );
                core.replaying = true;
                core.record_event(Record::done(&result, 20_000), Moment::default());
                assert!(
                    core.take_notification().is_empty(),
                    "historical Done is silent"
                );
            }
        }
    }
    #[test]
    fn cached_frames_keep_visible_rows_full_width_and_release_old_projection() {
        let mut core = Core::default();
        for n in 0..120 {
            core.row(Line::new(Style::Plain, &format!("row {n} literal")));
        }
        let mut local = local(20, 12);
        let first = core.frame(&mut local, Moment::default(), &Program::default());
        let again = core.frame(&mut local, Moment::default(), &Program::default());
        assert_eq!(first.rows, again.rows);
        assert_eq!(local.limit(), 20);
        assert!(local.rows.len() <= 12 && local.row_total > local.rows.len());
        local.back(12);
        let older = core.frame(&mut local, Moment::default(), &Program::default());
        assert_ne!(older.rows, first.rows);
        assert!(local.rows.len() <= 12);
    }

    fn asking(keys: Bindings, call: &str) -> Core {
        let mut core = Core {
            keys,
            ..Default::default()
        };
        let mut question = Question::new(3, 7, "literal".into(), "ask".into());
        question.call = call.into();
        core.ask_display(&Local::default(), question, Moment::default());
        core
    }
    #[test]
    fn approval_rows_do_not_depend_on_a_live_flag() {
        let core = asking(Bindings::default(), "literal command");
        let rows = core.question_rows(160, None);
        assert!(
            rows.iter()
                .any(|row| row.text().contains("literal command")),
            "the waiting call stays above the prompt: {rows:?}"
        );
        assert!(rows.len() > 1, "the keys stay below the call");
    }

    fn bindings(pairs: &[(&str, &[&str])]) -> Bindings {
        let map = pairs.iter().map(|(key, actions)| {
            (
                (*key).into(),
                actions.iter().map(|action| (*action).into()).collect(),
            )
        });
        Bindings::parse(&map.collect()).unwrap()
    }

    #[test]
    fn swapped_approval_labels_and_pointer_hits_name_the_same_literal_choice() {
        let keys = bindings(&[("n", &["approval.allow"]), ("y", &["approval.deny"])]);
        let core = asking(keys, "n runs it once");
        let rows = core.question_rows(160, None);
        let hints = rows.last().unwrap();
        assert_eq!(
            hints.text(),
            "n runs it once · y declines · cancel running turn (unbound)"
        );
        let hits = answers(hints, Some(3), &core.keys);
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].start, hits[0].end), (0, 14));
        assert_eq!(hits[0].click, Click::Answer(true, Some(3)));
        assert_eq!(hits[1].click, Click::Answer(false, Some(3)));
        let pinned = core.pinned(&local(160, 24), Moment::default(), None, 24);
        let call_row = pinned
            .rows
            .iter()
            .position(|row| row.text() == "? n runs it once");
        let hits = &pinned.hits[call_row.unwrap()];
        assert!(hits.is_empty(), "call text is not an approval control");
        assert!(answers(hints, Some(3), &bindings(&[])).is_empty());
    }

    #[test]
    fn clipped_call_markers_follow_rebound_twice_and_unbound_view_keys() {
        for (actions, wanted) in [
            (&["approval.view"][..], "alt+x shows the whole call"),
            (&["twice:approval.view"], "alt+x twice:shows the whole call"),
            (&[], "view the complete call (unbound)"),
        ] {
            let core = asking(
                bindings(&[("alt+x", actions)]),
                "first\nsecond\nthird\nfourth",
            );
            let rows = core.approval(160, 3, None);
            assert_eq!(rows.len(), 3);
            assert!(rows[1].text().ends_with(wanted), "{:?}", rows[1].text());
            assert!(!rows[1].text().contains("v shows the whole call"));
        }
        let chain = bindings(&[("a", &["approval.deny", "twice:approval.allow"])]);
        let row = Line::new(Style::Accent, "a declines → twice:runs it once");
        let hits = answers(&row, Some(3), &chain);
        assert!(hits.is_empty(), "a chain is not a single pointer choice");
    }
}

#[cfg(test)]
#[path = "detail_tests.rs"]
pub(crate) mod detail_tests;
