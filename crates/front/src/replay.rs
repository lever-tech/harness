//! One bounded owner replay: a checked cursor over owner sources, a staging
//! canvas that the same `Core` folds, and the target its completed rows adopt
//! into. Hosts only answer the reads it names, one `Read` at a time, and no
//! adapter folds a source or decides a seam. Native and page drive the same
//! replays: older, newer, live, details, and links alike.
//!
//! A refusal is a reseed. `Reply::Stale(head)` names the window that supersedes
//! this one, so the replay drops what it staged and starts again on that head;
//! it never shows the refusal, and it re-asks only what a user's action asked.
use crate::{
    line::Origin,
    state::{Core, Detail, Local},
    view::View,
};
use lh_core::{
    error::{Error, Result},
    projection::{LiveSeed, LiveSource, Read, Reply, Seed},
    time::Moment,
};

/// Where a completed replay's rows go.
pub(crate) enum Target {
    /// Before the window's oldest seam, evicting its newer edge.
    Older,
    /// After its newest seam, evicting its older edge.
    Newer,
    /// Over one call block's header, opened or closed.
    Detail(Detail),
    /// Nowhere: one provisional destination resolves from its source.
    Link,
    /// The whole window, replaced once every record of the latest head
    /// folded: a reload. `open` and `since`: see `View::reseed`.
    Latest {
        open: Option<bool>,
        since: Option<Moment>,
    },
}
impl Target {
    pub(crate) fn page(newer: bool) -> Self {
        if newer { Self::Newer } else { Self::Older }
    }
}
/// How many refusals one window is reseeded for before it is left standing:
/// a log that another view edits without pause is not something a reader can
/// follow, and no error of the reader's is shown for it.
const STALE_ATTEMPTS: u8 = 3;

enum Cursor {
    /// The owner's descriptor of the interval a page reads.
    Head(Read),
    Records(Box<Seed>),
    Live(LiveSeed),
}

pub struct Replay {
    pub(crate) target: Target,
    /// The window seam the page continues. The page is refused once it moves.
    origin: Option<Origin>,
    cursor: Cursor,
    pub(crate) canvas: Core,
    /// The browser's correlation of the read it asked for.
    pub(crate) asked: Option<u64>,
    /// The materialized display end a completed older page restores.
    through: u64,
    freeze: bool,
}
impl Replay {
    pub(crate) fn records(
        target: Target,
        origin: Option<Origin>,
        head: lh_core::Head,
        canvas: Core,
    ) -> Result<Self> {
        Ok(Self::new(
            target,
            origin,
            Cursor::Records(Box::new(Seed::new(head)?)),
            canvas,
        ))
    }
    pub(crate) fn live(
        target: Target,
        origin: Option<Origin>,
        source: LiveSource,
        canvas: Core,
    ) -> Result<Self> {
        Ok(Self::new(
            target,
            origin,
            Cursor::Live(LiveSeed::new(source)?),
            canvas,
        ))
    }
    fn new(target: Target, origin: Option<Origin>, cursor: Cursor, canvas: Core) -> Self {
        Self {
            target,
            origin,
            cursor,
            canvas,
            asked: None,
            through: 0,
            freeze: false,
        }
    }
    /// Resolves a large provisional destination through the same parser,
    /// rather than reparsing Markdown in the HTTP adapter or keeping the full
    /// href.
    pub fn link(source: LiveSource, row: u64, cell: Option<usize>, ordinal: usize) -> Result<Self> {
        let canvas = Core::link_canvas(&source, (row, cell, ordinal));
        Self::live(Target::Link, None, source, canvas)
    }
    pub fn finish_link(mut self) -> Result<String> {
        if self.need().is_some() {
            return Err(Error::new("ProjectionHead"));
        }
        self.canvas.flush();
        self.canvas.link_reply.ok_or(Error::new("ProjectionHead"))
    }
    /// The owner read this replay waits on, if any. A forward page stops
    /// inside a canonical text it already indexed.
    pub fn need(&self) -> Option<Read> {
        match &self.cursor {
            Cursor::Head(read) => Some(read.clone()),
            Cursor::Records(seed) => {
                if matches!(self.target, Target::Newer) && self.canvas.partial_text_page() {
                    return None;
                }
                let (index, offset) = seed.pending()?;
                Some(Read::Record {
                    revision: seed.head.revision,
                    index,
                    offset,
                })
            }
            Cursor::Live(seed) => {
                let (index, offset) = seed.pending()?;
                Some(Read::Live {
                    source: seed.source,
                    index,
                    offset,
                })
            }
        }
    }
    /// Folds one owner fragment that answers `need`; anything else is no
    /// answer to this read. A descriptor is the window's to check
    /// (`View::give`), and a refusal never reaches here: a host reseeds first.
    pub fn give(&mut self, reply: Reply, now: Moment) -> Result<()> {
        let Reply::Fragment(fragment) = reply else {
            return Err(Error::new("ProjectionReply"));
        };
        match &mut self.cursor {
            Cursor::Head(_) => return Err(Error::new("ProjectionReply")),
            Cursor::Records(seed) => {
                // This source streams no more text, so the replay is released
                // before another canvas is assembled.
                self.canvas.release_text_replay();
                let (index, source) = (fragment.index, fragment.source);
                if let Some(record) = seed.push(fragment)? {
                    self.canvas
                        .seed_display(record, &seed.head, index, source, now);
                }
            }
            Cursor::Live(seed) => {
                if let Some((position, line)) = seed.push(fragment)? {
                    let event = line.live.event();
                    self.canvas.followed_live(event, line.at, position, now);
                }
            }
        }
        Ok(())
    }
    pub fn detail(&self) -> Option<&Detail> {
        match &self.target {
            Target::Detail(query) => Some(query),
            _ => None,
        }
    }
    pub(crate) fn newer(&self) -> bool {
        matches!(self.target, Target::Newer)
    }
    fn revision(&self) -> [u64; 2] {
        match &self.cursor {
            Cursor::Head(Read::Before { revision, .. } | Read::After { revision, .. }) => *revision,
            Cursor::Head(_) => [u64::MAX; 2],
            Cursor::Records(seed) => seed.head.revision,
            Cursor::Live(seed) => seed.source.revision,
        }
    }
}

impl View {
    /// Starts paging older, or `newer`, from the window's own seam. `freeze`
    /// keeps a page host's materialized interval still while its reads are
    /// outstanding, where a native host reads synchronously. False means there
    /// is nothing to page.
    pub fn page(&mut self, newer: bool, freeze: bool) -> Result<bool> {
        self.page = None;
        self.forward_end = None;
        let Some((revision, captured_first, through)) = self.core.display else {
            return Ok(false);
        };
        let origin = self.core.seam(newer);
        let live = origin.and_then(|at| self.core.live_refill_source(at, newer));
        let read = if newer {
            let Some(at) = origin.filter(|_| self.core.detached) else {
                return Ok(false);
            };
            Read::After {
                revision,
                index: at.index,
            }
        } else {
            let first = origin.map_or(captured_first, |at| self.core.before_index(at));
            if live.is_none() && (first == 0 || origin.is_some_and(|at| at.position() == (0, 0, 0)))
            {
                self.core.done();
                return Ok(true);
            }
            Read::Before {
                revision,
                index: first,
            }
        };
        let mut replay = match (live, origin) {
            (Some(_), Some(at)) => {
                let replay = self.core.live_refill_begin(at, newer)?;
                if freeze {
                    self.core.freeze_window();
                }
                replay
            }
            _ => Replay::new(
                Target::page(newer),
                origin,
                Cursor::Head(read),
                self.core.page_canvas(),
            ),
        };
        replay.through = through;
        replay.freeze = freeze;
        self.page = Some(replay);
        Ok(true)
    }
    /// Reload the window from the owner's latest `head`, in both hosts. The
    /// window shown stays, whole, until every record folded on a canvas of
    /// its own; a reload that fails partway leaves it as it was.
    ///
    /// `open` is a native host's word, read with the head, on whether a turn
    /// runs; its questions stay, as its host tells their changes. A streamed
    /// reload (`None`) runs as the view does when it swaps in, and shows no
    /// question its authority does not announce again after it. `since` keeps
    /// a running turn's clock across the reset: the caller passes the moment
    /// the window it replaces was timed from, when the reset is that turn.
    pub fn reseed(
        &mut self,
        head: lh_core::Head,
        open: Option<bool>,
        since: Option<Moment>,
    ) -> Result<()> {
        self.seed = None;
        // A page or a block read against the window that is replaced answers
        // nothing: its seams and its revision are the old head's.
        self.page = None;
        self.detail = None;
        self.core.release_text_replay();
        let mut canvas = Core::new(self.core.meta.clone(), self.core.window);
        canvas.compacting = self.core.compacting;
        let mut local = Local {
            width: self.local.width,
            height: self.local.height,
            ..Local::default()
        };
        canvas.seed_begin(&mut local, &head, &self.program);
        let replay = Replay::records(Target::Latest { open, since }, None, head, canvas)?;
        match replay.need() {
            Some(_) => self.seed = Some(replay),
            None => self.reseeded(replay),
        }
        Ok(())
    }
    /// The owner refused a read of this window: the head it gave supersedes
    /// it, so reseed from that head, whole, and let the reader go on. `open`
    /// is the caller's word, as `reseed` takes it: a native host reads it with
    /// the head, a streamed view runs as it does when it swaps one in. A log
    /// that keeps changing is reseeded `STALE_ATTEMPTS` times and then left as
    /// it stands, with one note: nothing the reader did failed.
    pub fn stale(&mut self, head: Box<lh_core::Head>, open: Option<bool>) -> Result<()> {
        if self.stale_attempts >= STALE_ATTEMPTS {
            self.seed = None;
            self.page = None;
            self.detail = None;
            self.core.note("the log keeps changing");
            return Ok(());
        }
        // The status line says why the window comes back, as a reload does.
        // A reseed keeps the message it found.
        self.core.message = "the log changed; shown again".into();
        self.stale_attempts += 1;
        self.reseed(*head, open, None)
    }
    /// A completed reload replaces the window. It keeps the draft and its
    /// history, the shortcuts, the status line's message and facts, the
    /// queue, a native host's questions, and the agents; the viewport returns
    /// to the newest row, and replays of the old window end.
    fn reseeded(&mut self, replay: Replay) {
        // The window stood still long enough to be replaced whole: a later
        // refusal starts its own budget.
        self.stale_attempts = 0;
        let (Target::Latest { open, since }, Cursor::Records(seed)) =
            (replay.target, replay.cursor)
        else {
            unreachable!("a reload stages records");
        };
        let old = &mut self.core;
        let mut core = replay.canvas;
        // A reset of the turn this view already times keeps its clock: the
        // moment is the one the window showed, not the reset's.
        core.seed_end(
            &seed.head,
            since.or_else(|| open.unwrap_or(self.busy).then_some(self.now)),
        );
        core.rebase(old);
        let mut prompt = std::mem::take(&mut old.prompt);
        prompt.learned(std::mem::take(&mut core.prompt));
        core.prompt = prompt;
        core.meta = old.meta.clone();
        core.keys = old.keys.clone();
        core.aliases = old.aliases.clone();
        core.compacting = old.compacting;
        core.message = std::mem::take(&mut old.message);
        core.warming = old.warming.clone();
        core.log_failed = old.log_failed;
        core.children = std::mem::take(&mut old.children);
        core.agents = std::mem::take(&mut old.agents);
        core.pending = std::mem::take(&mut old.pending);
        core.pending_admissions = std::mem::take(&mut old.pending_admissions);
        if open.is_some() {
            core.asking = std::mem::take(&mut old.asking);
        }
        core.notification = std::mem::take(&mut old.notification);
        self.core = core;
        // A native read ends at its head; a stream's snapshot may name more.
        self.seen = match open {
            Some(_) => seed.head.end,
            None => self.seen.max(seed.head.end),
        };
        self.local.scroll = 0;
        self.local.anchor = None;
        self.local.wrap_width = 0;
        self.local.repaint = true;
        self.rebuilt();
    }
    /// Starts refilling the call block that a click asked for.
    pub fn relay(&mut self) -> Result<()> {
        let Some(query) = self.core.detail_query().cloned() else {
            // A click that turned a block here asks nothing of the owner: a
            // refill left from an earlier one has no query to answer now.
            self.detail = None;
            return Ok(());
        };
        if self.detail.as_ref().and_then(Replay::detail) == Some(&query) {
            return Ok(());
        }
        self.detail = None;
        self.detail = Some(self.core.detail_begin(query)?);
        Ok(())
    }
    /// The next owner read a native host makes: a reload first, then paging,
    /// then details.
    pub fn need(&self) -> Option<Read> {
        [&self.seed, &self.page, &self.detail]
            .into_iter()
            .find_map(|slot| slot.as_ref().and_then(Replay::need))
    }
    /// Asks each replay's next read once, under a fresh correlation.
    pub(crate) fn ask(&mut self, out: &mut Vec<crate::Cmd>) {
        for slot in [&mut self.page, &mut self.detail] {
            if let Some(replay) = slot
                && replay.asked.is_none()
                && let Some(read) = replay.need()
            {
                self.reads += 1;
                replay.asked = Some(self.reads);
                out.push(crate::Cmd::Read {
                    serial: self.reads,
                    read,
                });
            }
        }
    }
    /// The slot a reply answers: the correlated one, or a native host's
    /// first outstanding read. A reload is never asked by serial: a page host
    /// streams its fragments.
    fn slot(&mut self, serial: Option<u64>) -> Option<&mut Option<Replay>> {
        [&mut self.seed, &mut self.page, &mut self.detail]
            .into_iter()
            .find(|slot| {
                slot.as_ref().is_some_and(|replay| match serial {
                    Some(serial) => replay.asked == Some(serial),
                    None => replay.need().is_some(),
                })
            })
    }
    /// A read failed or its host gave it up, so that replay stops unadopted.
    pub fn read_failed(&mut self, serial: Option<u64>) {
        if let Some(replay) = self.slot(serial).and_then(Option::take)
            && let Some(query) = replay.detail()
        {
            self.core.detail_failed(query);
        }
    }
    /// Folds the owner's answer to the read `serial` asked, or to `need`. A
    /// stale answer is dropped, and a failed one stops its replay.
    pub fn give(&mut self, serial: Option<u64>, reply: Reply) -> Result<()> {
        let now = self.now;
        let Some(slot) = self.slot(serial) else {
            return Ok(());
        };
        let mut replay = slot.take().expect("found replay");
        replay.asked = None;
        let detail = replay.detail().cloned();
        let result = self.replay(replay, reply, now);
        if result.is_err()
            && let Some(query) = detail
        {
            self.core.detail_failed(&query);
        }
        result
    }
    fn replay(&mut self, mut replay: Replay, reply: Reply, now: Moment) -> Result<()> {
        if let Target::Latest { .. } = replay.target {
            // A refused fragment leaves the seam, and the window shown, as
            // they were.
            let given = replay.give(reply, now);
            if given.is_err() || replay.need().is_some() {
                self.seed = Some(replay);
                return given;
            }
            self.reseeded(replay);
            return Ok(());
        }
        if replay.detail().is_some() {
            replay.give(reply, now)?;
            if replay.need().is_some() {
                self.detail = Some(replay);
                return Ok(());
            }
            return self.core.detail_end(replay);
        }
        // A page whose seam moved, or whose edit revision changed, is stale.
        if self.core.seam(replay.newer()) != replay.origin
            || self.core.display.map(|at| at.0) != Some(replay.revision())
        {
            return Ok(());
        }
        match (&replay.cursor, reply) {
            (Cursor::Head(read), Reply::Head(head)) => {
                let read = read.clone();
                if self.head(&mut replay, &read, *head)? {
                    return Ok(());
                }
            }
            (_, reply) => replay.give(reply, now)?,
        }
        if replay.need().is_some() {
            self.page = Some(replay);
            return Ok(());
        }
        self.join(replay)
    }
    /// Checks the owner's descriptor against the read that asked for it. A
    /// cached canonical text adopts at once and returns true; otherwise its
    /// records stage on the canvas, with the semantic context of the seam.
    fn head(&mut self, replay: &mut Replay, read: &Read, head: lh_core::Head) -> Result<bool> {
        let (newer, origin) = (replay.newer(), replay.origin);
        let asked = match *read {
            Read::Before { index, .. } => head.records == index,
            Read::After { index, .. } => head.first <= index && head.records > index,
            _ => false,
        };
        if !asked || head.revision != replay.revision() {
            return Err(Error::new("ProjectionHead"));
        }
        if let Some(at) = origin
            && let Some(chunk) = self.core.canonical_page(&head, at, newer)?
        {
            if newer {
                self.core.append_refill(chunk);
            } else {
                if replay.freeze {
                    self.core.freeze_window();
                }
                self.core.prepend(chunk, 0);
            }
            return Ok(true);
        }
        replay.canvas.seed_head(&head);
        match origin {
            Some(at) if newer => replay.canvas.seed_after(&self.core, at),
            Some(at) => replay.canvas.before_context(&self.core, at),
            None => {}
        }
        self.core.release_text_replay();
        if !newer && replay.freeze {
            self.core.freeze_window();
        }
        replay.cursor = Cursor::Records(Box::new(Seed::new(head)?));
        Ok(false)
    }
    /// A completed page joins the window at its unchanged seam. An empty
    /// forward canonical interval continues into live text, else asks Latest.
    fn join(&mut self, mut replay: Replay) -> Result<()> {
        let newer = replay.newer();
        let origin = replay.origin;
        let head = match &replay.cursor {
            Cursor::Records(seed) => {
                let head = seed.head.clone();
                if seed.pending().is_none() {
                    replay.canvas.seed_end(&head, None);
                }
                Some(head)
            }
            Cursor::Live(seed) => {
                if self.core.live_source() != Some(seed.source) {
                    return Err(Error::new("ProjectionHead"));
                }
                replay.canvas.flush();
                None
            }
            Cursor::Head(_) => unreachable!("a page with a pending descriptor is not complete"),
        };
        let imported = !replay.canvas.body.is_empty();
        if imported || head.is_some() {
            match newer {
                true => self.core.append_refill(replay.canvas),
                false => self.core.prepend(replay.canvas, 0),
            }
        }
        let Some(head) = head else {
            if !imported && newer {
                self.forward_end = origin;
            }
            return Ok(());
        };
        if !newer {
            self.core.display = Some((head.revision, head.first, replay.through));
            if (self.core.origin()).is_some_and(|at| at.position() == (0, 0, 0)) {
                self.core.done();
            }
        }
        if newer
            && !imported
            && let Some(at) = origin
        {
            if self.core.live_source().is_some() {
                let mut live = self.core.live_refill_begin(at, true)?;
                if replay.freeze {
                    self.core.freeze_window();
                }
                live.freeze = replay.freeze;
                self.page = Some(live);
            } else {
                self.forward_end = origin;
            }
        }
        Ok(())
    }
}
