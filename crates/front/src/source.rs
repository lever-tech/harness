//! Where a row's drawn columns came from: the source it was written as.
//!
//! One logical row keeps one [`RowSource`]: what it draws, what it was
//! written as, and the small tree that turns the second into the first. Every
//! span of the drawn row carries a [`Slot`] naming that row and the byte of
//! its drawn text the span starts at, so a display column resolves to one
//! source byte and a byte range resolves back to the text to copy.
//!
//! Nothing here reads a clock, a file or the environment: it is arithmetic
//! over strings a caller already holds.
use std::{ops::Range, sync::Arc};

/// The most nodes one row's map may hold. A row past it keeps its drawn text
/// and copies that, never its source spelling: a bound, not a failure.
pub const NODES_MOST: usize = 4096;

/// The deepest nesting one row's map records, which bounds the walk that
/// reads it back. Past it a row is marked too, and copies its drawn text.
const DEPTH_MOST: usize = 64;

/// One run of a row's columns, and the bytes of a logical row it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub row: Arc<RowSource>,
    /// The byte offset into `row.shown` where this run starts.
    pub at: u32,
}

/// One logical row of a block: what it draws, what it was written as, and
/// how the second became the first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowSource {
    /// Its place in reading order within one block part, from zero. A
    /// selection anchors to it, so it must not change while a row stands.
    pub index: u32,
    /// The row as drawn: `Slot::at` indexes this.
    pub shown: Arc<str>,
    /// The row as written, escaped, when `map` restores its markers; `None`
    /// when `shown` is already the source.
    pub raw: Option<Arc<str>>,
    /// `None` when the row carries no marker, and when it carries more than
    /// [`NODES_MOST`] of them.
    pub map: Option<Box<Map>>,
    /// Structural source the row draws as chrome before its own text: a list
    /// marker with its indent (`"- "`), a quote's (`"> "`), a rule's
    /// (`"---"`). Copied when the selection reaches the row's first column.
    pub prefix: Option<Arc<str>>,
    /// Whether the row is prose, one table's cell, a rule or a blank line.
    pub place: Place,
}

/// What one logical row is: a row of prose, one cell of a table, a rule, or
/// the blank line that ends a paragraph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Place {
    /// A row of text, drawn as it was written once its markers come off.
    #[default]
    Row,
    /// One cell of a table, which copies as the table it belongs to.
    Cell {
        /// The row inside its table, zero for the header row.
        row: u32,
        /// The column inside its row.
        col: u32,
        /// The cells the table has, so an emitted row keeps the count.
        columns: u32,
        /// This row is the table's header row.
        header: bool,
    },
    /// A horizontal rule: drawn as one chrome row, copied as written.
    Rule,
    /// A blank source line inside a block: it copies as the break it is.
    Blank,
}

impl RowSource {
    /// A row whose drawn text is the source it was written as.
    pub fn own(shown: impl Into<Arc<str>>) -> Self {
        Self {
            shown: shown.into(),
            ..Self::default()
        }
    }

    /// A row drawn as `raw` through `map`.
    pub fn parsed(shown: impl Into<Arc<str>>, raw: impl Into<Arc<str>>, map: Map) -> Self {
        Self {
            shown: shown.into(),
            raw: Some(raw.into()),
            map: Some(Box::new(map)),
            ..Self::default()
        }
    }

    /// The structural source drawn before the row's own text.
    pub fn prefixed(mut self, prefix: impl Into<Arc<str>>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// The row's place in reading order.
    pub fn at(mut self, index: u32) -> Self {
        self.index = index;
        self
    }

    /// Whether the row is a cell, a rule or a blank line.
    pub fn placed(mut self, place: Place) -> Self {
        self.place = place;
        self
    }

    /// A blank source line: nothing drawn, copied as the break it is.
    pub fn blank() -> Self {
        Self {
            place: Place::Blank,
            ..Self::default()
        }
    }

    /// The row's drawn length, in bytes.
    pub fn len(&self) -> u32 {
        u32::try_from(self.shown.len()).unwrap_or(u32::MAX)
    }

    /// Whether the row draws no text at all: a rule, a blank line.
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }
}

/// The source text `from..to` of one logical row copies as.
///
/// A byte inside a character snaps out to that character, so a caller that
/// passed a column seam always gets whole text. The row's prefix is not part
/// of this: [`copy_whole`] is.
pub fn copy_row(row: &RowSource, from: u32, to: u32) -> String {
    if from >= to {
        return String::new();
    }
    let (from, to) = seam(&row.shown, from, to);

    let mut out = String::new();
    match (&row.map, &row.raw) {
        (Some(map), Some(raw)) => {
            map.emit(&row.shown, raw, from as u32, to as u32, &mut out);
        }
        _ => out.push_str(&row.shown[from..to]),
    }

    out
}

/// The whole row as it was written: its structural prefix, then the source
/// spelling of its text.
///
/// The row's own [`RowSource::raw`] is that spelling exactly, so a copy of the
/// whole row never depends on how its map is shaped. A selection *inside* the
/// row is [`copy_row`]'s question, and a row that is one inline node copies
/// that node's text there, as picking its words does.
pub fn copy_whole(row: &RowSource) -> String {
    let mut out = String::new();
    if let Some(prefix) = &row.prefix {
        out.push_str(prefix);
    }
    out.push_str(row.raw.as_deref().unwrap_or(&row.shown));

    out
}

/// The word around `at`: a run of word characters, or else the run of
/// non-space characters the pointer landed in. Past the text, the last one.
pub fn word_at(shown: &str, at: u32) -> Range<u32> {
    let (from, _) = seam(shown, at, at);
    let bytes = shown.as_bytes();
    let size = bytes.len();

    let mut start = from.min(size);
    if start == size && size > 0 {
        // A press past the last character picks the word it follows.
        start = shown
            .char_indices()
            .next_back()
            .map_or(0, |(offset, _)| offset);
    }
    while start < size && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    if start == size {
        return (start as u32)..(start as u32);
    }

    let word = bytes[start].is_ascii_alphanumeric() || bytes[start] == b'_';
    let fits = |byte: u8| match word {
        true => byte.is_ascii_alphanumeric() || byte == b'_',
        false => !byte.is_ascii_whitespace(),
    };
    let mut from = start;
    while from > 0 && fits(bytes[from - 1]) {
        from -= 1;
    }
    let mut to = start + 1;
    while to < size && fits(bytes[to]) {
        to += 1;
    }

    (from as u32)..(to as u32)
}

/// The whole row, with the spaces at either end left out.
pub fn row_span(shown: &str) -> Range<u32> {
    let from = shown.len() - shown.trim_start().len();
    let to = shown.trim_end().len();

    if to <= from {
        (from as u32)..(from as u32)
    } else {
        (from as u32)..(to as u32)
    }
}

/// `from..to`, each end moved out to a character boundary: a caller that
/// passed a display seam gets whole characters, never half of one.
fn seam(shown: &str, from: u32, to: u32) -> (usize, usize) {
    let size = shown.len();
    let mut start = usize::try_from(from).unwrap_or(size).min(size);
    while !shown.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = usize::try_from(to).unwrap_or(size).min(size);
    while end < size && !shown.is_char_boundary(end) {
        end += 1;
    }

    (start, end.min(size))
}

/// How a row's drawn bytes were spelled in the source it came from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Map {
    /// A tree in one arena: node zero is the row, and every other node is a
    /// child of the innermost open node when it was recorded.
    nodes: Box<[Node]>,
}

/// One node of a row's map.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Node {
    /// The bytes of `shown` this node covers, its children included.
    shown: Range<u32>,
    /// The node's own bytes in `raw`, delimiters and all.
    raw: Range<u32>,
    kind: NodeKind,
    /// The first child, in display order.
    child: Option<u32>,
    /// The next node with the same parent, in display order.
    next: Option<u32>,
}

/// What one node of a row's map is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    /// Visible text with one raw character per shown character.
    Text,
    /// One shown scalar with no one-to-one raw twin: a `\*` escape, a table's
    /// unescaped `\|`.
    Atom,
    /// Visible text that exists only after parsing: a link's `" (url)"`.
    Synth,
    /// A container whose `raw` holds its delimiters: `**`, `` ` ``, `[…]（…)`,
    /// `<…>`, the space pad of a code span.
    Wrap,
}

impl Map {
    /// Writes the source spelling of `shown[from..to]`.
    ///
    /// A node the selection covers whole is written as its source wrote it; a
    /// container the selection passes is written delimiters and all; a
    /// selection that starts and ends inside one node is written as the plain
    /// text it shows. So the markers come back exactly when the selection
    /// crosses them, and a word picked out of `` `foo.rs` `` stays `foo.rs`.
    fn emit(&self, shown: &str, raw: &str, from: u32, to: u32, out: &mut String) {
        self.emit_at(0, shown, raw, from, to, out);
    }

    fn emit_at(&self, index: u32, shown: &str, raw: &str, from: u32, to: u32, out: &mut String) {
        let Some(node) = self.nodes.get(index as usize) else {
            return;
        };
        if node.shown.end <= from || to <= node.shown.start {
            return;
        }

        let inside = node.shown.start <= from && to <= node.shown.end;
        let passes = from <= node.shown.start && node.shown.end <= to;
        match node.kind {
            NodeKind::Wrap if !(passes && !inside) => {
                let mut child = node.child;
                while let Some(index) = child {
                    self.emit_at(index, shown, raw, from, to, out);
                    child = self.nodes.get(index as usize).and_then(|node| node.next);
                }
            }
            NodeKind::Wrap => out.push_str(&raw[node.raw.start as usize..node.raw.end as usize]),
            NodeKind::Synth if passes => {
                out.push_str(&shown[node.shown.start as usize..node.shown.end as usize]);
            }
            _ if passes => out.push_str(&raw[node.raw.start as usize..node.raw.end as usize]),
            _ => {
                let at = from.max(node.shown.start);
                let end = to.min(node.shown.end);
                out.push_str(&shown[at as usize..end as usize]);
            }
        }
    }
}

/// Records one row's map while the inline scanner reads it, in one arena, so
/// a row pays one allocation and nothing is reparsed.
#[derive(Clone, Debug)]
pub(crate) struct MapBuilder {
    nodes: Vec<Node>,
    open: Vec<Open>,
    /// The row went over [`NODES_MOST`] or [`DEPTH_MOST`]: it copies what it
    /// draws.
    overflow: bool,
}

/// One container whose children are still being recorded, and the last of
/// them, so a sibling is appended without a walk.
#[derive(Clone, Copy, Debug)]
struct Open {
    node: u32,
    last: Option<u32>,
}

impl Default for MapBuilder {
    fn default() -> Self {
        Self {
            nodes: vec![Node {
                shown: 0..0,
                raw: 0..0,
                kind: NodeKind::Wrap,
                child: None,
                next: None,
            }],
            open: vec![Open {
                node: 0,
                last: None,
            }],
            overflow: false,
        }
    }
}

impl MapBuilder {
    /// Opens a container: the nodes recorded until [`Self::close`] are its
    /// children, in display order.
    pub(crate) fn wrap(&mut self) {
        let at = self.nodes.len();
        let deep = self.open.len() >= DEPTH_MOST;
        if self.overflow || at >= NODES_MOST || deep {
            self.overflow = true;
            self.open.push(Open {
                node: 0,
                last: None,
            });
            return;
        }

        let node = Node {
            shown: 0..0,
            raw: 0..0,
            kind: NodeKind::Wrap,
            child: None,
            next: None,
        };
        let index = self.push(node);
        self.open.push(Open {
            node: index,
            last: None,
        });
    }

    /// Closes the innermost container over the bytes it drew and wrote.
    pub(crate) fn close(&mut self, shown: Range<u32>, raw: Range<u32>) {
        let Some(open) = self.open.pop() else {
            return;
        };
        if self.overflow {
            return;
        }
        if let Some(node) = self.nodes.get_mut(open.node as usize) {
            node.shown = shown;
            node.raw = raw;
        }
    }

    /// Records one leaf: visible text, an escape, or a URL that is not source.
    pub(crate) fn node(&mut self, kind: NodeKind, shown: Range<u32>, raw: Range<u32>) {
        if self.overflow {
            return;
        }
        if self.nodes.len() >= NODES_MOST {
            self.overflow = true;
            return;
        }

        self.push(Node {
            shown,
            raw,
            kind,
            child: None,
            next: None,
        });
    }

    /// Adds a tree built beside this one, drawn `shown` bytes further along.
    pub(crate) fn splice(&mut self, sub: Self, shown: u32) {
        if self.overflow || sub.overflow {
            self.overflow = true;
            return;
        }
        let added = sub.nodes.len() - 1;
        if added == 0 {
            return;
        }
        if self.nodes.len() + added > NODES_MOST {
            self.overflow = true;
            return;
        }

        let base = self.nodes.len() as u32;
        let shift = |index: u32| match index {
            0 => None,
            index => Some(base + index - 1),
        };
        for node in &sub.nodes[1..] {
            let mut node = node.clone();
            node.shown = node.shown.start + shown..node.shown.end + shown;
            node.child = node.child.and_then(shift);
            node.next = node.next.and_then(shift);
            self.nodes.push(node);
        }

        let mut top = sub.nodes[0].child.and_then(shift);
        while let Some(index) = top {
            self.link(index);
            top = self.nodes[index as usize].next;
        }
    }

    /// The map, `None` when the row has no marker or went over the bound.
    pub(crate) fn finish(mut self, shown: u32, raw: u32) -> Option<Map> {
        if self.overflow || self.nodes.len() <= 1 {
            return None;
        }

        self.nodes[0].shown = 0..shown;
        self.nodes[0].raw = 0..raw;
        let map = Map {
            nodes: self.nodes.into_boxed_slice(),
        };
        #[cfg(debug_assertions)]
        debug_assert!(map.partitions(shown), "a map's leaves partition its row");

        Some(map)
    }

    fn push(&mut self, node: Node) -> u32 {
        let index = self.nodes.len() as u32;
        self.nodes.push(node);
        self.link(index);

        index
    }

    /// Appends `index` to the innermost open node's children.
    fn link(&mut self, index: u32) {
        let Some(open) = self.open.last().copied() else {
            return;
        };
        match open.last {
            Some(last) => self.nodes[last as usize].next = Some(index),
            None => self.nodes[open.node as usize].child = Some(index),
        }
        if let Some(open) = self.open.last_mut() {
            open.last = Some(index);
        }
    }
}

#[cfg(debug_assertions)]
impl Map {
    /// Every top-level node abuts the one before it, and together they cover
    /// the row: the invariant every walk of the map relies on.
    fn partitions(&self, shown: u32) -> bool {
        let Some(root) = self.nodes.first() else {
            return false;
        };
        let mut at = 0;
        let mut child = root.child;
        while let Some(index) = child {
            let Some(node) = self.nodes.get(index as usize) else {
                return false;
            };
            if node.shown.start != at {
                return false;
            }
            at = node.shown.end;
            child = node.next;
        }

        at == shown
    }
}

#[cfg(test)]
#[path = "source/tests.rs"]
mod tests;
