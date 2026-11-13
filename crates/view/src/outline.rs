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
//! - group: its children when open, one summary line when closed (the calls
//!   between two answers, what a rewind left behind).
//!
//! The first column of a row is its glyph, and a click on it folds: a leaf
//! at the left edge folds itself, and every row of a group's child folds
//! the group, so a long list closes from anywhere in it. The rest of a row
//! belongs to its block.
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

    /// A plain block's lines; a leaf's header; a closed group's summary.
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
    pub key: K,
    pub part: Part,
    pub depth: usize,
    pub glyph: Glyph,
    /// What a click on the glyph folds or unfolds.
    pub folds: Option<K>,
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

    /// Columns the glyph and the indent before it take.
    pub fn gutter(&self) -> usize {
        gutter(self.depth, self.glyph != Glyph::None)
    }
}

fn gutter(depth: usize, marked: bool) -> usize {
    match (depth, marked) {
        (0, false) => 0,
        (0, true) => 2,
        (depth, _) => depth * 2,
    }
}

/// Where the rows stand on the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scroll<K> {
    /// The last row is at the bottom, whatever is added.
    Follow,
    /// This row is on screen row `at`, whatever changes around it.
    Pin { key: K, part: Part, at: usize },
}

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
    height: usize,
}

impl<K: Copy + Ord, L> Default for Outline<K, L> {
    fn default() -> Self {
        Self {
            toggled: BTreeSet::new(),
            cursor: None,
            scroll: Scroll::Follow,
            lines: BTreeMap::new(),
            rows: Vec::new(),
            height: 0,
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

    /// Lays the tree out for a screen of `width` by `height`. Everything
    /// else reads this layout, so it comes first after any change.
    pub fn lay(
        &mut self,
        blocks: &[Block<K>],
        content: &impl Content<K, Line = L>,
        width: usize,
        height: usize,
    ) {
        self.height = height;

        let mut kept = BTreeMap::new();
        let mut rows = Vec::new();

        // The group each depth is under, and whether a closed one hides
        // everything deeper than it.
        let mut groups: Vec<K> = Vec::new();
        let mut hidden: Option<usize> = None;
        // An empty row is due before the next row: it begins something at
        // the left edge, be it a block or an open group's first child.
        let mut apart = false;

        for (index, block) in blocks.iter().enumerate() {
            if hidden.is_some_and(|depth| block.depth > depth) {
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

            if let Shape::Group { .. } = block.shape
                && open
            {
                groups.resize(block.depth + 1, block.key);
                continue;
            }

            let marked = block.depth > 0 || block.shape != Shape::Plain;
            let room = width.saturating_sub(gutter(block.depth, marked));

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
                    key: block.key,
                    part: Part::Gap,
                    depth: 0,
                    glyph: Glyph::None,
                    folds: None,
                    lines: None,
                });
            }

            // At the left edge a block folds itself; under a group, every
            // row of it folds the group.
            let (first, further, folds) = match (parent, block.shape) {
                (Some(parent), _) if last => (Glyph::Last, Glyph::Blank, Some(parent)),
                (Some(parent), _) => (Glyph::Branch, Glyph::Rail, Some(parent)),
                (None, Shape::Plain) => (Glyph::None, Glyph::None, None),
                (None, _) if open => (Glyph::Open, Glyph::Rail, Some(block.key)),
                (None, _) => (Glyph::Closed, Glyph::Blank, Some(block.key)),
            };
            // A closed group under a group shows that it opens.
            let first = match block.shape {
                Shape::Group { .. } => Glyph::Closed,
                _ => first,
            };
            let folds = match block.shape {
                Shape::Group { .. } => Some(block.key),
                _ => folds,
            };

            for line in 0..lines.head.len() {
                rows.push(Row {
                    key: block.key,
                    part: Part::Head(line),
                    depth: block.depth,
                    glyph: if line == 0 { first } else { further },
                    folds,
                    lines: Some(lines.head.clone()),
                });
            }

            if let (true, Some(body)) = (shows_body, &lines.body) {
                for line in 0..body.len() {
                    rows.push(Row {
                        key: block.key,
                        part: Part::Body(line),
                        depth: block.depth,
                        glyph: further,
                        folds,
                        lines: Some(body.clone()),
                    });
                }
            }

            if let Shape::Group { .. } = block.shape {
                hidden = Some(block.depth);
            }
            kept.insert(block.key, lines);
        }

        self.lines = kept;
        self.rows = rows;
        self.settle();
    }

    /// Reports the block's own fold state, regardless of its parent's glyph.
    pub fn is_open(&self, block: &Block<K>) -> bool {
        let default = match block.shape {
            Shape::Plain => return true,
            Shape::Leaf { open } | Shape::Group { open } => open,
        };

        default != self.toggled.contains(&block.key)
    }

    /// After a layout: a cursor or a pin whose block no longer shows moves
    /// to the nearest thing that does.
    fn settle(&mut self) {
        let shown = |key: &K| self.index(*key, Part::Head(0)).is_some();

        if self.cursor.is_some_and(|key| !shown(&key)) {
            self.cursor = None;
        }
        if let Scroll::Pin { key, part, .. } = self.scroll
            && self.place(key, part).is_none()
        {
            self.scroll = Scroll::Follow;
        }
    }

    fn index(&self, key: K, part: Part) -> Option<usize> {
        (self.rows.iter()).position(|row| row.key == key && row.part == part)
    }

    /// Where a pin holds: its row, or the first row of what an open group
    /// shows instead of a line of its own.
    fn place(&self, key: K, part: Part) -> Option<usize> {
        let under = || (self.rows.iter()).position(|row| row.folds == Some(key));

        self.index(key, part).or_else(under)
    }

    /// Every row, top to bottom.
    pub fn rows(&self) -> &[Row<K, L>] {
        &self.rows
    }

    /// The first row on screen.
    pub fn top(&self) -> usize {
        let most = self.rows.len().saturating_sub(self.height);

        match self.scroll {
            Scroll::Follow => most,
            Scroll::Pin { key, part, at } => {
                let row = self.place(key, part).unwrap_or(most);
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
        let most = self.rows.len().saturating_sub(self.height);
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
            self.scroll = Scroll::Pin {
                key: row.key,
                part: row.part,
                at,
            };
        }
    }

    /// Folds or unfolds `key`. Lay out again afterwards. While following,
    /// the end stays in sight; otherwise what was folded stays on the screen
    /// row its first line was on.
    pub fn toggle(&mut self, key: K) {
        if !self.toggled.remove(&key) {
            self.toggled.insert(key);
        }
        if self.follows() {
            return;
        }

        let of_it =
            |row: &Row<K, L>| row.part != Part::Gap && (row.key == key || row.folds == Some(key));

        if let Some(at) = self.screen().iter().position(of_it) {
            self.scroll = Scroll::Pin {
                key,
                part: Part::Head(0),
                at,
            };
        }
    }

    /// Sets every fold, keeping the selection or its visible replacement on screen.
    pub fn fold_all(&mut self, blocks: &[Block<K>], open: bool) {
        let at = self
            .screen()
            .iter()
            .position(|row| {
                Some(row.key) == self.cursor || row.folds.is_some() && row.folds == self.cursor
            })
            .unwrap_or(0);
        let mut target = self.cursor;
        let mut parents = Vec::new();

        for (index, block) in blocks.iter().enumerate() {
            parents.truncate(block.depth);

            if Some(block.key) == self.cursor {
                if !open && !parents.is_empty() {
                    target = parents.first().copied();
                } else if open && matches!(block.shape, Shape::Group { .. }) {
                    target = blocks[index + 1..]
                        .iter()
                        .take_while(|child| child.depth > block.depth)
                        .find(|child| !matches!(child.shape, Shape::Group { .. }))
                        .map(|child| child.key)
                        .or(target);
                }
            }

            let default = match block.shape {
                Shape::Plain => continue,
                Shape::Leaf { open } => open,
                Shape::Group { open } => {
                    parents.resize(block.depth + 1, block.key);
                    open
                }
            };

            if default == open {
                self.toggled.remove(&block.key);
            } else {
                self.toggled.insert(block.key);
            }
        }

        if let Some(key) = target {
            self.cursor = Some(key);
            self.scroll = Scroll::Pin {
                key,
                part: Part::Head(0),
                at,
            };
        }
    }

    /// What a click on screen row `y`, column `x` means.
    pub fn hit(&self, x: usize, y: usize) -> Option<Hit<K>> {
        let row = self.screen().get(y)?;
        if row.part == Part::Gap {
            return None;
        }

        let gutter = row.gutter();
        let on_glyph = gutter > 0 && (gutter - 2..gutter).contains(&x);

        match row.folds {
            Some(key) if on_glyph => Some(Hit::Fold(key)),
            _ => Some(Hit::Block {
                key: row.key,
                part: row.part,
                column: x.saturating_sub(gutter),
            }),
        }
    }

    /// Moves the cursor from block to block, and brings it on screen.
    pub fn step(&mut self, step: Step) {
        let mut blocks: Vec<K> = Vec::new();
        for row in &self.rows {
            if row.part != Part::Gap && blocks.last() != Some(&row.key) {
                blocks.push(row.key);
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
            let row = match from_top {
                true => self.screen().first(),
                false => self.screen().last(),
            };
            let at = row.and_then(|row| blocks.iter().position(|key| *key == row.key));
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
                    .find(|row| row.key == blocks[from])
                    .and_then(|row| row.folds.filter(|group| *group != row.key));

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
    }

    /// Selects a visible block and brings it on screen; an unknown key does nothing.
    pub fn go(&mut self, key: K) {
        if self.index(key, Part::Head(0)).is_some() {
            self.cursor = Some(key);
            self.reveal(key);
        }
    }

    /// Brings the head of `key` on screen, moving the rows as little as
    /// that takes.
    fn reveal(&mut self, key: K) {
        let Some(first) = self.index(key, Part::Head(0)) else {
            return;
        };
        let rows = (self.rows.iter()).filter(|row| row.key == key && row.part != Part::Gap);
        let last = first + rows.count().saturating_sub(1);

        let top = self.top();
        let bottom = top + self.height.saturating_sub(1);

        if first < top {
            self.pin(first, 0);
        } else if last > bottom {
            // A block taller than the screen shows from its head.
            let at = (self.height.saturating_sub(1)).saturating_sub(last - first);
            self.pin(first, at);

            if last + 1 == self.rows.len() && last - first < self.height {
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
