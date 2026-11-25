//! One tree on screen: what is folded, where the cursor is, and which rows
//! show.
//!
//! Its owner describes the tree as [`Block`]s in reading order, each with a
//! depth, and supplies their lines through [`Content`]. The outline keeps
//! what the person did to it by key: a block that moves, grows or is read
//! in again stays folded, selected and in place.
//!
//! Three shapes make every tree lh shows:
//!
//! - plain: lines that are always there (a prompt, an answer);
//! - leaf: a header, and a body under it when open (a call and its output);
//! - group: a summary, then its children when open (the calls between two
//!   answers, what a rewind left behind).
//!
//! Only a chevron discloses its item. Branches and rails mark the tree;
//! the rest of a row belongs to its block.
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

    /// A plain block's lines; a leaf's header; a group's summary.
    fn head(&self, key: &K, width: usize) -> Vec<Self::Line>;

    /// What an open leaf shows under its header.
    fn body(&self, key: &K, width: usize) -> Vec<Self::Line>;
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
    /// This row is on screen row `at`, whatever changes around it.
    Pin { key: K, part: Part, at: usize },
    /// Banner row `row` is at the top of the screen.
    Top(usize),
}

/// Snapshot of an outline's scroll position for temporary viewport probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollState<K>(Scroll<K>);

struct Lines<L> {
    stamp: u64,
    width: usize,
    head: Rc<[L]>,
    body: Option<Rc<[L]>>,
}

pub struct Outline<K, L> {
    /// Blocks the person set against their shape's default.
    toggled: BTreeSet<K>,
    cursor: Option<K>,
    scroll: Scroll<K>,
    lines: BTreeMap<K, Lines<L>>,
    rows: Vec<Row<K, L>>,
    width: usize,
    height: usize,
    focused: bool,
    tail_space: bool,
}

impl<K: Copy + Ord, L> Default for Outline<K, L> {
    fn default() -> Self {
        Self {
            toggled: BTreeSet::new(),
            cursor: None,
            scroll: Scroll::Follow,
            lines: BTreeMap::new(),
            rows: Vec::new(),
            width: 0,
            height: 0,
            focused: false,
            tail_space: false,
        }
    }
}

/// A step of the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Up,
    Down,
    First,
    Last,
    /// Out of the group this block is in: the group closes and holds the
    /// cursor. Lay out again afterwards.
    Out,
}

impl<K: Copy + Ord, L> Outline<K, L> {
    /// Discard content caches; the next lay refreshes lines, retaining folds, cursor and scroll.
    pub fn invalidate_lines(&mut self) {
        self.lines.clear();
    }

    /// Width of the last layout in terminal columns.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Whether the outline currently owns focus.
    pub fn focused(&self) -> bool {
        self.focused
    }

    /// Record whether the outline currently owns focus so a selected plain
    /// depth-0 block reserves one gutter column for its bar without clipping.
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// Update the viewport height without re-laying the cached rows.
    pub fn set_height(&mut self, height: usize) {
        self.height = height;
    }

    /// Capture the current scroll anchor so a tentative viewport change can roll back.
    pub fn scroll_state(&self) -> ScrollState<K> {
        ScrollState(self.scroll)
    }

    /// Restore a scroll anchor captured by [`Self::scroll_state`].
    pub fn restore_scroll(&mut self, state: ScrollState<K>) {
        self.scroll = state.0;
    }

    /// Retire a provisional block. Its successor, if any, takes its place
    /// and fold. Lines draw afresh.
    pub(crate) fn finish(&mut self, from: K, to: Option<K>) {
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
        if self.cursor == Some(from) {
            self.cursor = to;
        }
        if let Scroll::Pin { key, part, at } = self.scroll
            && key == from
        {
            self.scroll = to.map_or(Scroll::Follow, |key| Scroll::Pin { key, part, at });
        }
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
        let old_bottom = top + self.height.saturating_sub(1);
        let cursor_fit = (!self.follows())
            .then_some(self.cursor)
            .flatten()
            .and_then(|key| {
                let first = self.index(key, Part::Head(0))?;
                let last = self.block_end(key)?;
                let visible = self.height > 0 && first >= top && last <= old_bottom;
                visible.then_some((key, last - first))
            });

        self.width = width;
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
                });
            }
        }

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

            let marked = block.depth > 0 || block.shape != Shape::Plain;
            let selected_plain =
                self.focused && !marked && self.cursor == Some(block.key) && width >= 2;
            let base = if selected_plain {
                1
            } else {
                gutter(block.depth, marked)
            };
            // A narrow screen still keeps a column for the text.
            let gutter = base.min(width.saturating_sub(1));
            let room = width.saturating_sub(gutter);

            let fresh = |lines: &Lines<L>| lines.stamp == block.stamp && lines.width == room;
            let mut lines = match self.lines.remove(&block.key) {
                Some(lines) if fresh(&lines) => lines,
                _ => Lines {
                    stamp: block.stamp,
                    width: room,
                    head: content.head(&block.key, room).into(),
                    body: None,
                },
            };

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

        // If a previously fully-visible selected block grew taller (for example
        // when reserving its focus gutter caused an extra wrapped row), keep
        // its bottom visible.
        if let Some((key, old_span)) = cursor_fit
            && self.height > 0
            && self.cursor == Some(key)
            && !self.follows()
            && let (Some(first), Some(last)) = (self.index(key, Part::Head(0)), self.block_end(key))
            && last - first > old_span
        {
            let bottom = self.top() + self.height.saturating_sub(1);
            if last > bottom {
                self.reveal(key);
            }
        }
    }

    /// Reports the block's own fold state, regardless of its parent's glyph.
    pub fn is_open(&self, block: &Block<K>) -> bool {
        let default = match block.shape {
            Shape::Plain => return true,
            Shape::Leaf { open } | Shape::Group { open } => open,
        };

        default != self.toggled.contains(&block.key)
    }

    /// A closed group hides `key`: a cursor or a pin on it is on the group
    /// from now on, so closing never loses the place.
    fn stand_in(&mut self, key: K, group: K, top: usize) {
        if self.cursor == Some(key) {
            self.cursor = Some(group);
        }
        if let Scroll::Pin {
            key: pinned, at, ..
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

    /// A cursor on what is no longer in the layout is dropped; a pin on a
    /// part that went moves to the head that stands for it.
    fn settle(&mut self, held: Option<usize>) {
        if let Some(key) = self.cursor
            && self.index(key, Part::Head(0)).is_none()
        {
            self.cursor = None;
        }
        if let Scroll::Pin { key, part, at } = self.scroll
            && self.index(key, part).is_none()
        {
            let at = held.unwrap_or(at);

            self.scroll = match self.index(key, Part::Head(0)) {
                Some(_) => Scroll::Pin {
                    key,
                    part: Part::Head(0),
                    at,
                },
                None => Scroll::Follow,
            };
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
        self
    }

    fn last_top(&self) -> usize {
        let has_blocks = self.rows.iter().any(|row| row.key.is_some());
        let gap = usize::from(self.tail_space && self.height > 1 && has_blocks);
        self.rows
            .len()
            .saturating_add(gap)
            .saturating_sub(self.height)
    }

    /// The first row on screen.
    pub fn top(&self) -> usize {
        let most = self.last_top();

        match self.scroll {
            Scroll::Follow => most,
            Scroll::Top(row) => row.min(most),
            Scroll::Pin { key, part, at } => {
                let row = self.index(key, part).unwrap_or(most);
                row.saturating_sub(at).min(most)
            }
        }
    }

    /// The rows on screen.
    pub fn screen(&self) -> &[Row<K, L>] {
        let top = self.top();
        let end = (top + self.height).min(self.rows.len());

        &self.rows[top..end]
    }

    /// Whether the last row is kept at the bottom.
    pub fn follows(&self) -> bool {
        self.scroll == Scroll::Follow
    }

    pub fn cursor(&self) -> Option<K> {
        self.cursor
    }

    /// Moves the rows by `lines`, down the tree when positive. At the end
    /// it follows again.
    pub fn scroll(&mut self, lines: isize) {
        let most = self.last_top();
        let top = self.top().saturating_add_signed(lines).min(most);

        self.pin(top, 0);
        if top == most {
            self.scroll = Scroll::Follow;
        }
    }

    pub fn follow(&mut self) {
        self.scroll = Scroll::Follow;
    }

    /// Keeps row `index` on screen row `at`.
    fn pin(&mut self, index: usize, at: usize) {
        if let Some(row) = self.rows.get(index) {
            self.scroll = match row.key {
                Some(key) => Scroll::Pin {
                    key,
                    part: row.part,
                    at,
                },
                None => Scroll::Top(index.saturating_sub(at)),
            };
        }
    }

    /// Folds or unfolds `key`. Lay out again afterwards. While following,
    /// the end stays in sight; otherwise what the pin holds stays on its
    /// screen row.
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

        let gutter = row.gutter();
        let on_glyph = gutter >= 2 && (gutter - 2..gutter).contains(&x);

        if on_glyph && matches!(row.glyph, Glyph::Closed | Glyph::Open) {
            return Some(Hit::Fold(key));
        }

        Some(Hit::Block {
            key,
            part: row.part,
            column: x.saturating_sub(gutter),
        })
    }

    /// Moves the cursor from block to block, and brings it on screen.
    pub fn step(&mut self, step: Step) {
        let mut blocks: Vec<K> = Vec::new();
        for row in &self.rows {
            if let Some(key) = row.key
                && row.part != Part::Gap
                && blocks.last() != Some(&key)
            {
                blocks.push(key);
            }
        }
        if blocks.is_empty() {
            return;
        }

        // Without a cursor, a step starts from what is on screen.
        let at = (self.cursor)
            .and_then(|cursor| blocks.iter().position(|key| *key == cursor))
            .map(|at| at as isize);
        let edge = |from_top: bool| {
            let mut keys = self
                .screen()
                .iter()
                .filter_map(|row| (row.part != Part::Gap).then_some(row.key).flatten());
            let row = if from_top {
                keys.next()
            } else {
                keys.next_back()
            };
            let at = row.and_then(|row| blocks.iter().position(|key| *key == row));
            at.unwrap_or(0) as isize
        };
        let last = blocks.len() as isize - 1;

        let to = match (step, at) {
            (Step::First, _) => 0,
            (Step::Last, _) => last,
            (Step::Up, Some(at)) => at - 1,
            (Step::Down, Some(at)) => at + 1,
            (Step::Up, None) => edge(false),
            (Step::Down, None) => edge(true),
            (Step::Out, at) => {
                let from = at.unwrap_or(0).clamp(0, last) as usize;
                let under = (self.rows.iter())
                    .find(|row| row.key == Some(blocks[from]))
                    .and_then(|row| row.parent);

                match under {
                    // Its children show, so it is open: this closes it.
                    Some(group) => {
                        self.toggle(group);
                        self.cursor = Some(group);
                        return;
                    }
                    None => from as isize,
                }
            }
        };

        let key = blocks[to.clamp(0, last) as usize];
        self.go(key);
        if step == Step::First
            && self.top() > 0
            && self.block_end(key).is_some_and(|end| end < self.height)
        {
            self.pin(0, 0);
        }
    }

    /// Selects a visible block and brings it on screen; an unknown key does nothing.
    pub fn go(&mut self, key: K) {
        if self.index(key, Part::Head(0)).is_some() {
            self.cursor = Some(key);
            self.reveal(key);
        }
    }

    fn block_end(&self, key: K) -> Option<usize> {
        let first = self.index(key, Part::Head(0))?;
        let count = (self.rows.iter())
            .filter(|row| row.key == Some(key) && row.part != Part::Gap)
            .count();

        Some(first + count.saturating_sub(1))
    }

    /// Brings the head of `key` on screen, moving the rows as little as
    /// that takes.
    fn reveal(&mut self, key: K) {
        let Some(first) = self.index(key, Part::Head(0)) else {
            return;
        };
        let Some(last) = self.block_end(key) else {
            return;
        };

        let top = self.top();
        let bottom = top + self.height.saturating_sub(1);

        if first < top {
            self.pin(first, 0);
        } else if last > bottom {
            // A block taller than the screen shows from its head.
            let at = (self.height.saturating_sub(1)).saturating_sub(last - first);
            self.pin(first, at);

            if last + 1 == self.rows.len() && first >= self.last_top() {
                self.scroll = Scroll::Follow;
            }
        }
    }
}

/// What a click landed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit<K> {
    /// The glyph column: fold or unfold this.
    Fold(K),
    /// The block's own line, `column` columns into it.
    Block { key: K, part: Part, column: usize },
}

/// Whether no later block shares this one's parent.
fn is_last<K>(blocks: &[Block<K>], index: usize) -> bool {
    let depth = blocks[index].depth;
    let next = blocks[index + 1..]
        .iter()
        .find(|block| block.depth <= depth);

    next.is_none_or(|block| block.depth < depth)
}
