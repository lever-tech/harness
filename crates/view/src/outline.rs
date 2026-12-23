//! One tree on screen: what is folded, where the reading position is, and
//! which rows show.
//!
//! Its owner describes the tree as [`Block`]s in reading order, each with a
//! depth, and supplies their lines through [`Content`]. The outline keeps
//! what the person did to it: a block that moves, grows or is read in again
//! stays folded and in place, and the block the screen begins with is what
//! the person is reading.
//!
//! Three shapes make every tree lh shows:
//!
//! - plain: lines that are always there (a prompt, an answer);
//! - leaf: a header, and a body under it when open (a call and its output);
//! - group: a summary, then its children when open (the calls between two
//!   answers).
//!
//! Branches and rails mark the tree; the rest of a row belongs to its
//! block, and a press anywhere on a head row is a press on that block.
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block<K> {
    pub key: K,
    /// 0 at the left edge. A block one deeper than the one before is its
    /// child, and only a group has children.
    pub depth: usize,
    pub shape: Shape,
    /// Changes when the block's lines do.
    pub stamp: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Plain,
    /// `open`: how it is until the person folds it.
    Leaf {
        open: bool,
    },
    Group {
        open: bool,
    },
}

/// The lines of a block, `width` columns wide at most.
pub trait Content<K> {
    type Line;

    /// Whether the block's work is not done: its own, or what a closed group
    /// stands for. The outline moves one of these per chain, the deepest the
    /// person can see.
    fn moving(&self, _key: &K) -> bool {
        false
    }

    /// A plain block's lines; a leaf's header; a group's summary. `mover` is
    /// whether this block is the one that moves on the screen: the deepest of
    /// its chain whose work is going, or the closed group standing in for it.
    fn head(&self, key: &K, width: usize, mover: bool) -> Vec<Self::Line>;

    /// What an open leaf shows under its header.
    fn body(&self, key: &K, width: usize) -> Vec<Self::Line>;

    /// When the block's first row laid out at `width` next paints something
    /// else; `None` where it paints one thing for as long as the work goes.
    /// A client wakes for these and no oftener. `mover` is whether this block
    /// wears the mark of work still going: a row that does not still has its
    /// own time to keep, where it keeps one.
    fn turning(&self, _key: &K, _width: usize, _mover: bool) -> Option<u64> {
        None
    }
}

/// One mover per chain: of the blocks the person can see, the deepest whose
/// work is not done. A closed group is the deepest of what it hides, so the
/// blocks under it never move in its place.
fn movers<K>(blocks: &[Block<K>], open: &[bool], moving: impl Fn(&K) -> bool) -> Vec<bool> {
    // What the person can see: no block deeper than a group they closed.
    let mut visible = vec![false; blocks.len()];
    let mut closed: Option<usize> = None;

    for (at, block) in blocks.iter().enumerate() {
        if closed.is_some_and(|depth| block.depth > depth) {
            continue;
        }
        closed = None;
        visible[at] = true;
        if !open[at] {
            closed = Some(block.depth);
        }
    }

    // Read back to front: every block already read that is deeper than this
    // one is under it, so a mover there leaves this one still.
    let mut mover = vec![false; blocks.len()];
    let mut deepest: Option<usize> = None;

    for at in (0..blocks.len()).rev() {
        if !visible[at] || !moving(&blocks[at].key) {
            continue;
        }
        let depth = blocks[at].depth;
        if deepest.is_some_and(|moved| moved > depth) {
            continue;
        }
        mover[at] = true;
        deepest = Some(depth);
    }

    mover
}

/// What stands in a row's first column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    None,
    /// `▸`
    Closed,
    /// `▾`
    Open,
    /// `├`
    Branch,
    /// `└`
    Last,
    /// `│`, beside the further lines of a block that is not the last.
    Rail,
    /// Beside the further lines of the last.
    Blank,
}

impl Glyph {
    /// How it is painted, in two columns: the mark and a space, or two
    /// spaces where nothing is marked. What shows a tree spells it here.
    pub fn mark(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Closed => "▸ ",
            Self::Open => "▾ ",
            Self::Branch => "├ ",
            Self::Last => "└ ",
            Self::Rail => "│ ",
            Self::Blank => "  ",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    /// The empty row that sets a block at the left edge apart from the one
    /// above.
    Gap,
    Head(usize),
    Body(usize),
}

/// One row of the laid-out tree.
pub struct Row<K, L> {
    /// The block this row belongs to, or `None` for a banner row above the tree.
    pub key: Option<K>,
    pub part: Part,
    pub glyph: Glyph,
    /// Columns the indent and the glyph take on this screen.
    gutter: usize,
    /// The group this block stands under: where a step out of it goes.
    parent: Option<K>,
    lines: Option<Rc<[L]>>,
    /// For the row a moving block wears its mark on: when that mark next
    /// paints something else.
    turning: Option<u64>,
}

impl<K, L> Row<K, L> {
    pub fn line(&self) -> Option<&L> {
        let lines = self.lines.as_ref()?;

        match self.part {
            Part::Gap => None,
            Part::Head(index) | Part::Body(index) => lines.get(index),
        }
    }

    /// Columns the indent and the glyph take on this screen.
    pub fn gutter(&self) -> usize {
        self.gutter
    }

    /// The enclosing group block, if any.
    pub fn parent(&self) -> Option<&K> {
        self.parent.as_ref()
    }

    /// When this row next paints something else, where it moves at all: the
    /// frame a client has to wake for, and the only one it has to.
    pub fn turning(&self) -> Option<u64> {
        self.turning
    }
}

impl<K: Copy, L> Clone for Row<K, L> {
    fn clone(&self) -> Self {
        Self {
            key: self.key,
            part: self.part,
            glyph: self.glyph,
            gutter: self.gutter,
            parent: self.parent,
            lines: self.lines.clone(),
            turning: self.turning,
        }
    }
}

/// The cells a block's own words have on a surface `width` wide: the screen
/// less the column its depth and its mark stand in, and less the two columns
/// an unfolded list keeps clear at the right. A caller outside the layout
/// needs the same bound to know where a row's words end.
pub fn room<K>(width: usize, block: &Block<K>) -> usize {
    let marked = block.depth > 0 || block.shape != Shape::Plain;
    // A narrow screen still keeps a column for the text.
    let gutter = gutter(block.depth, marked).min(width.saturating_sub(1));
    let padding = if block.depth > 0 { 2 } else { 0 };

    width
        .saturating_sub(gutter)
        .saturating_sub(padding)
        .max(usize::from(width > 0))
}

fn gutter(depth: usize, marked: bool) -> usize {
    match (depth, marked) {
        (depth, false) => depth * 2,
        (depth, true) => depth * 2 + 2,
    }
}

/// Where the rows stand on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scroll<K> {
    /// The last row is at the bottom, whatever is added.
    Follow,
    /// This row is on screen row `at`, whatever changes around it. `past`:
    /// it keeps that row even where the history then ends above the bottom
    /// of the screen. The rows under the end stay empty until more is said
    /// and fills them, which is when the view follows again.
    Pin {
        key: K,
        part: Part,
        at: usize,
        past: bool,
    },
    /// Banner row `row` is at the top of the screen.
    Top(usize),
}

/// Where a screen's rows come from.
#[derive(Clone, Copy)]
struct Window {
    top: usize,
    end: usize,
}

struct Lines<L> {
    stamp: u64,
    width: usize,
    /// Whether these rows were drawn as the one that moves on their chain: a
    /// fold that gives the motion to another block draws them anew.
    mover: bool,
    head: Rc<[L]>,
    body: Option<Rc<[L]>>,
}

pub struct Outline<K, L> {
    /// Blocks the person set against their shape's default.
    toggled: BTreeSet<K>,
    scroll: Scroll<K>,
    lines: BTreeMap<K, Lines<L>>,
    rows: Vec<Row<K, L>>,
    /// The rows on screen, the first of them row `first` of `rows`: computed
    /// once from `rows`, `height` and `scroll`.
    screen: Vec<Row<K, L>>,
    first: usize,
    height: usize,
    tail_space: bool,
    /// The block a person pressed: see [`Outline::choose`].
    chosen: Option<K>,
}

impl<K: Copy + Ord, L> Default for Outline<K, L> {
    fn default() -> Self {
        Self {
            toggled: BTreeSet::new(),
            scroll: Scroll::Follow,
            lines: BTreeMap::new(),
            rows: Vec::new(),
            screen: Vec::new(),
            first: 0,
            height: 0,
            tail_space: false,
            chosen: None,
        }
    }
}

impl<K: Copy + Ord, L> Outline<K, L> {
    /// Discard content caches; the next lay refreshes lines, retaining folds and scroll.
    pub fn invalidate_lines(&mut self) {
        self.lines.clear();
    }

    /// Retire a provisional block. Its successor, if any, takes its place
    /// and fold. Lines draw afresh.
    pub fn finish(&mut self, from: K, to: Option<K>) {
        self.rows.retain_mut(|row| {
            if row.key != Some(from) {
                return true;
            }
            row.key = to;
            to.is_some()
        });

        if self.toggled.remove(&from)
            && let Some(to) = to
        {
            self.toggled.insert(to);
        }
        if let Scroll::Pin {
            key,
            part,
            at,
            past,
        } = self.scroll
            && key == from
        {
            self.scroll = to.map_or(Scroll::Follow, |key| Scroll::Pin {
                key,
                part,
                at,
                past,
            });
        }
        self.refresh_screen();
    }

    /// Lays the tree out for a screen of `width` by `height`. Everything
    /// else reads this layout, so it comes first after any change.
    pub fn lay(
        &mut self,
        blocks: &[Block<K>],
        content: &impl Content<K, Line = L>,
        width: usize,
        height: usize,
    ) {
        self.lay_with(Vec::new(), blocks, content, width, height);
    }

    /// Lays `header` rows at the top of the scrollable tree, followed by
    /// `blocks` for a screen of `width` by `height`. Header rows scroll with
    /// the tree and are never selected or folded.
    pub fn lay_with(
        &mut self,
        header: Vec<L>,
        blocks: &[Block<K>],
        content: &impl Content<K, Line = L>,
        width: usize,
        height: usize,
    ) {
        // Where the pin holds now: the part it sits on may be about to go.
        let top = self.top();
        let held = self.held(top);

        self.height = height;

        let mut kept = BTreeMap::new();
        let mut rows = Vec::new();

        if !header.is_empty() {
            let header: Rc<[L]> = header.into();
            for line in 0..header.len() {
                rows.push(Row {
                    key: None,
                    part: Part::Head(line),
                    glyph: Glyph::None,
                    gutter: 0,
                    parent: None,
                    lines: Some(header.clone()),
                    turning: None,
                });
            }
        }

        // Which block of a chain moves: the deepest the person can see whose
        // work is not done, while a closed group stands for what it hides.
        let open: Vec<bool> = blocks.iter().map(|block| self.is_open(block)).collect();
        let mover = movers(blocks, &open, |key| content.moving(key));

        // The group each depth is under, and the closed one that hides
        // everything deeper than it.
        let mut groups: Vec<K> = Vec::new();
        let mut hidden: Option<(usize, K)> = None;
        // An empty row is due before the next row: it begins something at
        // the left edge, be it a block or an open group's first child.
        let mut apart = false;

        for (index, block) in blocks.iter().enumerate() {
            if let Some((depth, group)) = hidden
                && block.depth > depth
            {
                self.stand_in(block.key, group, top);
                continue;
            }
            hidden = None;
            groups.truncate(block.depth);

            if block.depth == 0 {
                apart = !rows.is_empty();
            }

            let parent = groups.last().copied();
            let open = self.is_open(block);
            let last = is_last(blocks, index);

            let room = room(width, block);
            // The column the block's own words stand clear of.
            let marked = block.depth > 0 || block.shape != Shape::Plain;
            let gutter = gutter(block.depth, marked).min(width.saturating_sub(1));

            let fresh = |lines: &Lines<L>| {
                lines.stamp == block.stamp && lines.width == room && lines.mover == mover[index]
            };
            let mut lines = match self.lines.remove(&block.key) {
                Some(lines) if fresh(&lines) => lines,
                _ => Lines {
                    stamp: block.stamp,
                    width: room,
                    mover: mover[index],
                    head: content.head(&block.key, room, mover[index]).into(),
                    body: None,
                },
            };

            // When the row this block moves on next paints something else: a
            // block the person does not see moving is asked nothing.
            let turning = content.turning(&block.key, room, mover[index]);

            let shows_body = matches!(block.shape, Shape::Leaf { .. }) && open;
            if shows_body && lines.body.is_none() {
                lines.body = Some(content.body(&block.key, room).into());
            }

            if std::mem::take(&mut apart) {
                rows.push(Row {
                    key: Some(block.key),
                    part: Part::Gap,
                    glyph: Glyph::None,
                    gutter: 0,
                    parent: None,
                    lines: None,
                    turning: None,
                });
            }

            let (first, further) = match (block.shape, parent) {
                (Shape::Plain, Some(_)) if last => (Glyph::Last, Glyph::Blank),
                (Shape::Plain, Some(_)) => (Glyph::Branch, Glyph::Rail),
                (Shape::Plain, None) => (Glyph::None, Glyph::None),
                (_, _) if open => (Glyph::Open, Glyph::Rail),
                (_, _) => (Glyph::Closed, Glyph::Blank),
            };

            for line in 0..lines.head.len() {
                rows.push(Row {
                    key: Some(block.key),
                    part: Part::Head(line),
                    glyph: if line == 0 { first } else { further },
                    gutter,
                    parent,
                    lines: Some(lines.head.clone()),
                    turning: match line {
                        0 => turning,
                        _ => None,
                    },
                });
            }

            if let (true, Some(body)) = (shows_body, &lines.body) {
                for line in 0..body.len() {
                    rows.push(Row {
                        key: Some(block.key),
                        part: Part::Body(line),
                        glyph: further,
                        gutter,
                        parent,
                        lines: Some(body.clone()),
                        turning: None,
                    });
                }
            }

            if let Shape::Group { .. } = block.shape {
                if open {
                    groups.resize(block.depth + 1, block.key);
                } else {
                    hidden = Some((block.depth, block.key));
                }
            }
            kept.insert(block.key, lines);
        }

        self.lines = kept;
        self.rows = rows;
        self.settle(held);
        self.fill();
        self.refresh_screen();
    }

    /// Reports the block's own fold state, regardless of its parent's glyph.
    pub fn is_open(&self, block: &Block<K>) -> bool {
        let default = match block.shape {
            Shape::Plain => return true,
            Shape::Leaf { open } | Shape::Group { open } => open,
        };

        default != self.toggled.contains(&block.key)
    }

    /// A closed group hides `key`: a pin on it is on the group from now on,
    /// so closing never loses the place.
    fn stand_in(&mut self, key: K, group: K, top: usize) {
        if let Scroll::Pin {
            key: pinned,
            at,
            past,
            ..
        } = self.scroll
            && pinned == key
        {
            // The group's head keeps the screen row it had.
            let at = match self.index(group, Part::Head(0)) {
                Some(index) => index.saturating_sub(top),
                None => at,
            };

            self.scroll = Scroll::Pin {
                key: group,
                part: Part::Head(0),
                at,
                past,
            };
        }
    }

    /// The screen row the pinned block's head has now: where a pin on one
    /// of its parts stands when that part goes.
    fn held(&self, top: usize) -> Option<usize> {
        let Scroll::Pin { key, .. } = self.scroll else {
            return None;
        };

        self.index(key, Part::Head(0))
            .map(|index| index.saturating_sub(top))
    }

    /// A pin on a part that went moves to the head that stands for it.
    fn settle(&mut self, held: Option<usize>) {
        if let Scroll::Pin {
            key,
            part,
            at,
            past,
        } = self.scroll
            && self.index(key, part).is_none()
        {
            let at = held.unwrap_or(at);

            self.scroll = match self.index(key, Part::Head(0)) {
                Some(_) => Scroll::Pin {
                    key,
                    part: Part::Head(0),
                    at,
                    past,
                },
                None => Scroll::Follow,
            };
        }
    }

    /// Once what is said reaches the bottom again, a view that stood past the
    /// end of the history follows it.
    fn fill(&mut self) {
        if let Scroll::Pin {
            key,
            part,
            at,
            past: true,
        } = self.scroll
            && let Some(row) = self.index(key, part)
            && row.saturating_sub(at) <= self.last_top()
        {
            self.scroll = Scroll::Follow;
        }
    }

    fn index(&self, key: K, part: Part) -> Option<usize> {
        (self.rows.iter()).position(|row| row.key == Some(key) && row.part == part)
    }

    /// Every row, top to bottom.
    pub fn rows(&self) -> &[Row<K, L>] {
        &self.rows
    }

    /// Leave one unselectable row after the last content row, when there is room.
    pub fn with_tail_space(mut self) -> Self {
        self.tail_space = true;
        self.refresh_screen();
        self
    }

    /// Whether any block is laid out, past any banner rows.
    fn has_blocks(&self) -> bool {
        self.rows.iter().any(|row| row.key.is_some())
    }

    /// The empty row the end of the history keeps clear of what is under it.
    fn gap(&self) -> usize {
        usize::from(self.tail_space && self.height > 1 && self.has_blocks())
    }

    /// The furthest a window can stand down the content rows: at the end it
    /// keeps the tail row clear, and a sheet shorter than the screen stands at
    /// the top.
    fn last_top(&self) -> usize {
        self.rows
            .len()
            .saturating_add(self.gap())
            .saturating_sub(self.height)
    }

    /// The content row a scroll intent asks for, clamped to the rows there
    /// are and to the end of the scrollable history.
    fn intended_top(&self, most: usize) -> usize {
        let top = match self.scroll {
            Scroll::Follow => most,
            Scroll::Top(row) => row.min(most),
            Scroll::Pin {
                key,
                part,
                at,
                past,
            } => {
                let top = self.index(key, part).unwrap_or(most).saturating_sub(at);

                match past {
                    true => top,
                    false => top.min(most),
                }
            }
        };

        top.min(self.rows.len())
    }

    /// What a screen shows. A sheet shorter than the screen stands at its top,
    /// and the rows under its end are left to the painter's own fill.
    fn window(&self) -> Window {
        let top = self.intended_top(self.last_top());
        let end = top.saturating_add(self.height).min(self.rows.len());

        Window { top, end }
    }

    /// Rebuilds the screen rows from the one canonical window.
    fn refresh_screen(&mut self) {
        let window = self.window();

        self.screen = self.rows[window.top..window.end].to_vec();
        self.first = window.top;
    }

    /// The first content row on screen.
    pub fn top(&self) -> usize {
        self.window().top
    }

    /// The screen slot `index` in `rows` stands on, where it is on screen.
    pub fn screen_row(&self, index: usize) -> Option<usize> {
        let at = index.checked_sub(self.first)?;

        (at < self.screen.len()).then_some(at)
    }

    /// The rows on screen.
    pub fn screen(&self) -> &[Row<K, L>] {
        &self.screen
    }

    /// When a row on the screen next paints something else, if one does: the
    /// frame the client has to wake for while nothing else happens. A row
    /// scrolled off the screen moves for nobody.
    pub fn turning(&self) -> Option<u64> {
        (self.screen().iter()).filter_map(Row::turning).min()
    }

    /// Whether the last row is kept at the bottom.
    pub fn follows(&self) -> bool {
        self.scroll == Scroll::Follow
    }

    /// Whether the end of the history is on screen: there is nothing further
    /// down to go to.
    pub fn at_end(&self) -> bool {
        self.top() >= self.last_top()
    }

    /// Moves the rows by `lines`, down the tree when positive. At the end
    /// it follows again. No scroll makes blank rows under the history; one
    /// that finds some there moves back over them.
    pub fn scroll(&mut self, lines: isize) {
        let now = self.top();
        let top = now
            .saturating_add_signed(lines)
            .min(self.last_top().max(now));
        if top == now {
            return;
        }

        self.chosen = None;
        self.stand(top, top, 0);
        self.refresh_screen();
    }

    /// The screen row the head of `key` stands on, where it is on screen.
    pub fn place(&self, key: K) -> Option<usize> {
        self.screen_row(self.index(key, Part::Head(0))?)
    }

    /// Puts the head of `key` on screen row `at`: after a fold, what was
    /// pressed is still under the pointer.
    pub fn keep(&mut self, key: K, at: usize) {
        if let Some(row) = self.index(key, Part::Head(0)) {
            self.stand(row.saturating_sub(at), row, at);
            self.refresh_screen();
        }
    }

    /// Names the block a person pressed as the one they read, and moves
    /// nothing. It is that until the rows are scrolled or it leaves the
    /// screen.
    pub fn choose(&mut self, key: K) {
        self.chosen = Some(key);
    }

    /// Stands with content row `top` first on screen, held by `row` on screen
    /// row `at`: following at the end exactly, and past it with blank rows
    /// under the history.
    fn stand(&mut self, top: usize, row: usize, at: usize) {
        let most = self.last_top();
        if top == most {
            self.scroll = Scroll::Follow;
            return;
        }

        self.pin(row, at);
        if let Scroll::Pin { past, .. } = &mut self.scroll {
            *past = top > most;
        }
    }

    pub fn follow(&mut self) {
        self.chosen = None;
        self.scroll = Scroll::Follow;
        self.refresh_screen();
    }

    /// Keeps row `index` on screen row `at`.
    fn pin(&mut self, index: usize, at: usize) {
        if let Some(row) = self.rows.get(index) {
            self.scroll = match row.key {
                Some(key) => Scroll::Pin {
                    key,
                    part: row.part,
                    at,
                    past: false,
                },
                None => Scroll::Top(index.saturating_sub(at)),
            };
        }
    }

    /// Sets `key` against what it is now. Lay out again afterwards: while
    /// following the end stays in sight, and otherwise what the pin holds
    /// stays on its screen row.
    pub fn toggle(&mut self, key: K) {
        if !self.toggled.remove(&key) {
            self.toggled.insert(key);
        }
    }

    /// Forgets every fold the person made: each block is as its shape says
    /// again. Lay out again afterwards. What the pin holds, or the end
    /// while following, stays on its screen row.
    pub fn unfold(&mut self) {
        self.toggled.clear();
    }

    /// What a click on screen row `y`, column `x` means.
    pub fn hit(&self, x: usize, y: usize) -> Option<Hit<K>> {
        let row = self.screen().get(y)?;
        let key = row.key?;
        if row.part == Part::Gap {
            return None;
        }

        Some(Hit {
            key,
            part: row.part,
            column: x.saturating_sub(row.gutter()),
        })
    }

    /// Puts the head of `key` at the top of the screen where the screen can
    /// scroll: that block is what the person is reading from now on. A sheet
    /// that fits keeps all of it visible and still names the block read. An
    /// unknown key does nothing.
    pub fn show(&mut self, key: K) {
        if let Some(index) = self.index(key, Part::Head(0)) {
            self.chosen = None;
            self.pin(index, 0);
            self.refresh_screen();
        }
    }

    /// Puts the first row of the layout at the top: the beginning of the
    /// history, with the rows a page adds later coming above it. A pin
    /// would stand on the row it named; an index is what walking back needs.
    pub fn start(&mut self) {
        self.chosen = None;
        self.scroll = Scroll::Top(0);
        self.refresh_screen();
    }

    /// The block a person pressed, while it is on screen, and otherwise the
    /// block the screen begins with: the first row on screen that
    /// belongs to one, past any banner row and the blank row between two
    /// blocks. This is the block a person is reading, and what the verbs
    /// that act on "this one" act on.
    pub fn here(&self) -> Option<K> {
        if let Some(key) = self.chosen
            && self.screen().iter().any(|row| row.key == Some(key))
        {
            return Some(key);
        }

        // A pin names the block the person asked for. Where the screen ends
        // before that row reaches the top, it is still what they asked for,
        // and the next jump must start after it.
        if let Scroll::Pin {
            key,
            part: Part::Head(0),
            at: 0,
            ..
        } = self.scroll
            && self.index(key, Part::Head(0)).is_some()
        {
            return Some(key);
        }

        (self.screen().iter())
            .find(|row| row.key.is_some() && row.part != Part::Gap)
            .and_then(|row| row.key)
    }
}

/// What a click landed on: a block's own row, `column` columns into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit<K> {
    pub key: K,
    pub part: Part,
    pub column: usize,
}

/// Whether no later block shares this one's parent.
fn is_last<K>(blocks: &[Block<K>], index: usize) -> bool {
    let depth = blocks[index].depth;
    let next = blocks[index + 1..]
        .iter()
        .find(|block| block.depth <= depth);

    next.is_none_or(|block| block.depth < depth)
}
