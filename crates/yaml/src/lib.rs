//! YAML syntax becomes a bounded tree of text, with source positions kept
//! through alias expansion. Schema interpretation and file access live above it.
//!
//! A map may take another map's fields with the merge key: `{<<: *base, a: 1}`
//! reads as if the fields of `base` were written where `<<` stands, except
//! those the map writes itself. The copy is one level deep: a field is taken
//! or replaced whole.
#![deny(unsafe_code, unreachable_pub, clippy::pub_use)]

use saphyr_parser::{Event, Parser, ScalarStyle, ScanError};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// A one-based source position, including on nodes copied through an alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub line: u32,
    pub column: u32,
}

/// A YAML value and the position where it was first written.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub mark: Mark,
    pub value: Value,
}

/// Untyped YAML data. Maps keep written order and have scalar keys only.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// Decoded text; plain means no quotes or block-scalar indicator was written.
    Scalar {
        text: String,
        plain: bool,
    },
    List(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

/// A positioned failure whose name distinguishes syntax, policy and limits.
#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub mark: Mark,
    pub name: &'static str,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.mark.line, self.mark.column, self.message
        )
    }
}

impl std::error::Error for Error {}

/// Input bytes, expanded nodes (keys included), and nesting with the root at one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    pub bytes: usize,
    pub nodes: usize,
    pub depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 1_048_576,
            nodes: 100_000,
            depth: 64,
        }
    }
}

fn error(mark: Mark, name: &'static str, message: impl Into<String>) -> Error {
    Error {
        mark,
        name,
        message: message.into(),
    }
}

fn position(line: usize, column: usize) -> Result<Mark, Error> {
    match (u32::try_from(line), u32::try_from(column)) {
        (Ok(line), Ok(column)) => Ok(Mark { line, column }),
        _ => Err(error(
            Mark {
                line: u32::MAX,
                column: u32::MAX,
            },
            "PositionLimit",
            format!(
                "source position exceeds {}; shorten the document or line",
                u32::MAX
            ),
        )),
    }
}

fn bound(mark: Mark, name: &'static str, kind: &str, number: usize) -> Error {
    error(
        mark,
        name,
        format!("{kind} limit {number} exceeded; use a smaller or shallower document"),
    )
}

// The arena stores each written value once; alias edges refer only to completed
// entries. Sizes/heights describe the expanded tree. Expansion happens only
// after the entire document has passed its budgets, never into an anchor cache.
type Id = usize;

enum Data {
    Scalar { text: String, plain: bool },
    List(Vec<Id>),
    Map(Vec<(Id, Id)>),
}

struct Entry {
    mark: Mark,
    data: Data,
    size: usize,
    height: usize,
}

struct Frame {
    entry: Entry,
    anchor: usize,
    key: Option<Id>,
    keys: BTreeSet<String>,
    /// The map holds a merge key, to resolve when it is complete.
    merge: bool,
}

struct Reader<'a> {
    limits: &'a Limits,
    arena: Vec<Entry>,
    stack: Vec<Frame>,
    anchors: BTreeMap<usize, Option<Id>>,
    root: Option<Id>,
    nodes: usize,
}

impl Reader<'_> {
    fn charge(&mut self, count: usize, height: usize, mark: Mark) -> Result<(), Error> {
        if height > self.limits.depth.saturating_sub(self.stack.len()) {
            return Err(bound(mark, "DepthLimit", "depth", self.limits.depth));
        }
        self.nodes = self
            .nodes
            .checked_add(count)
            .filter(|n| *n <= self.limits.nodes)
            .ok_or_else(|| bound(mark, "NodeLimit", "expanded node", self.limits.nodes))?;
        Ok(())
    }

    fn attach(&mut self, id: Id) -> Result<(), Error> {
        let child = &self.arena[id];
        let Some(frame) = self.stack.last_mut() else {
            self.root = Some(id);
            return Ok(());
        };
        frame.entry.size += child.size;
        frame.entry.height = frame.entry.height.max(child.height + 1);
        match &mut frame.entry.data {
            Data::List(items) => items.push(id),
            Data::Map(items) => {
                if let Some(key) = frame.key.take() {
                    items.push((key, id));
                } else {
                    let Data::Scalar { text, plain } = &child.data else {
                        return Err(error(
                            child.mark,
                            "NonScalarKey",
                            "use a scalar mapping key",
                        ));
                    };
                    let merge = *plain && text == "<<";
                    let repeated = if merge {
                        std::mem::replace(&mut frame.merge, true)
                    } else {
                        !frame.keys.insert(text.clone())
                    };
                    if repeated {
                        return Err(error(
                            child.mark,
                            "DuplicateKey",
                            "duplicate mapping key; remove or rename the repeated key",
                        ));
                    }
                    frame.key = Some(id);
                }
            }
            Data::Scalar { .. } => unreachable!(),
        }
        Ok(())
    }

    fn insert(&mut self, entry: Entry, anchor: usize) -> Result<(), Error> {
        let id = self.arena.len();
        self.arena.push(entry);
        if anchor != 0 {
            self.anchors.insert(anchor, Some(id));
        }
        self.attach(id)
    }

    /// Put the fields `<<` names where it stands. A field the map writes
    /// itself, anywhere in it, stays the map's; of several sources the first
    /// that has a field gives it. The sources are complete, so their own
    /// merge keys are resolved already, and nothing is copied: the taken
    /// fields are the arena's. The budgets were charged for the sources
    /// whole, which is never less than what is taken.
    fn merge(&self, frame: &mut Frame) -> Result<(), Error> {
        let Data::Map(written) = &frame.entry.data else {
            unreachable!()
        };
        let text = |id: Id| match &self.arena[id].data {
            Data::Scalar { text, plain } => (text.as_str(), *plain),
            _ => unreachable!("keys are scalars"),
        };
        let mut taken = BTreeSet::new();
        let mut pairs = Vec::new();

        for &(key, value) in written {
            if text(key) != ("<<", true) {
                pairs.push((key, value));
                continue;
            }
            let sources = match &self.arena[value].data {
                Data::Map(_) => std::slice::from_ref(&value),
                Data::List(items) => items.as_slice(),
                Data::Scalar { .. } => &[],
            };
            let maps = sources.iter().map(|id| match &self.arena[*id].data {
                Data::Map(fields) => Some(fields),
                _ => None,
            });
            let Some(maps) = maps.collect::<Option<Vec<_>>>().filter(|m| !m.is_empty()) else {
                return Err(error(
                    self.arena[key].mark,
                    "MergeKey",
                    "`<<` takes a map or a list of maps, as in `<<: *base`",
                ));
            };

            for &(key, value) in maps.into_iter().flatten() {
                let name = text(key).0;
                if !frame.keys.contains(name) && taken.insert(name) {
                    pairs.push((key, value));
                }
            }
        }
        frame.entry.data = Data::Map(pairs);
        Ok(())
    }

    fn alias(&mut self, anchor: usize, mark: Mark) -> Result<(), Error> {
        let id = match self.anchors.get(&anchor) {
            Some(Some(id)) => *id,
            Some(None) => {
                return Err(error(
                    mark,
                    "RecursiveAlias",
                    "alias is inside its own anchor; remove that reference",
                ));
            }
            None => {
                return Err(error(
                    mark,
                    "UnknownAnchor",
                    "define the anchor before using its alias",
                ));
            }
        };
        let entry = &self.arena[id];
        self.charge(entry.size, entry.height, mark)?;
        self.attach(id)
    }

    /// Takes a scalar written at `mark`.
    fn scalar(
        &mut self,
        text: String,
        plain: bool,
        anchor: usize,
        mark: Mark,
    ) -> Result<(), Error> {
        self.charge(1, 1, mark)?;

        let entry = Entry {
            mark,
            data: Data::Scalar { text, plain },
            size: 1,
            height: 1,
        };

        self.insert(entry, anchor)
    }

    /// Begins a list or a map: what follows is inside it until it closes.
    fn open(&mut self, data: Data, anchor: usize, tagged: bool, mark: Mark) -> Result<(), Error> {
        if tagged {
            return Err(error(
                mark,
                "ExplicitTag",
                "remove the explicit collection tag",
            ));
        }

        // Reject collection keys before allocating any of their children.
        let key = |frame: &Frame| matches!(frame.entry.data, Data::Map(_)) && frame.key.is_none();
        if self.stack.last().is_some_and(key) {
            return Err(error(mark, "NonScalarKey", "use a scalar mapping key"));
        }

        self.charge(1, 1, mark)?;
        if anchor != 0 {
            self.anchors.insert(anchor, None);
        }

        let entry = Entry {
            mark,
            data,
            size: 1,
            height: 1,
        };
        self.stack.push(Frame {
            entry,
            anchor,
            key: None,
            keys: BTreeSet::new(),
            merge: false,
        });

        Ok(())
    }

    /// Ends the list or map that is open, with what a merge key gave it.
    fn close(&mut self) -> Result<(), Error> {
        let mut frame = self.stack.pop().expect("parser pairs collection events");

        if frame.merge {
            self.merge(&mut frame)?;
        }

        self.insert(frame.entry, frame.anchor)
    }
}

/// Read one document without inferring scalar types or interpreting includes.
/// Empty/comment-only input is an empty plain scalar. Anchors expand within
/// the same budgets as written nodes; copied nodes retain definition marks,
/// and so do the fields a merge key takes.
pub fn read(text: &str, limits: &Limits) -> Result<Node, Error> {
    let start = Mark { line: 1, column: 1 };
    if text.len() > limits.bytes {
        return Err(bound(start, "ByteLimit", "input byte", limits.bytes));
    }

    let mut reader = Reader {
        limits,
        arena: Vec::new(),
        stack: Vec::new(),
        anchors: BTreeMap::new(),
        root: None,
        nodes: 0,
    };
    let mut documents = 0;

    for parsed in Parser::new_from_str(text) {
        let (event, span) = match parsed {
            Ok(event) => event,
            Err(stopped) => return Err(unparsed(&stopped)?),
        };
        let mark = position(span.start.line(), span.start.col() + 1)?;

        match event {
            Event::StreamStart | Event::Nothing | Event::DocumentEnd => {}
            Event::StreamEnd => break,
            Event::DocumentStart(_) => {
                documents += 1;
                if documents > 1 {
                    return Err(error(
                        mark,
                        "MultipleDocuments",
                        "read exactly one YAML document; split the documents into separate files",
                    ));
                }
            }
            Event::Alias(anchor) => reader.alias(anchor, mark)?,
            Event::Scalar(text, style, anchor, tag) => {
                if tag.is_some() {
                    return Err(error(
                        mark,
                        "ExplicitTag",
                        "remove the explicit tag; the schema decides the scalar type",
                    ));
                }
                let plain = style == ScalarStyle::Plain;

                reader.scalar(text.into_owned(), plain, anchor, mark)?;
            }
            Event::SequenceStart(anchor, tag) => {
                reader.open(Data::List(Vec::new()), anchor, tag.is_some(), mark)?;
            }
            Event::MappingStart(anchor, tag) => {
                reader.open(Data::Map(Vec::new()), anchor, tag.is_some(), mark)?;
            }
            Event::SequenceEnd | Event::MappingEnd => reader.close()?,
        }
    }

    if documents == 0 {
        let unwritten = |line: &str| line.trim().is_empty() || line.trim_start().starts_with('#');
        let empty = text.trim_start_matches('\u{feff}').lines().all(unwritten);

        if !empty {
            return Err(error(start, "NoDocument", "provide one YAML document"));
        }
        reader.scalar(String::new(), true, 0, start)?;
    }

    let root = reader
        .root
        .ok_or_else(|| error(start, "NoDocument", "provide one YAML document"))?;

    Ok(expand(root, &reader.arena))
}

/// Why the parser stopped, as an error of this reader; `Err` when where it
/// stopped is no position.
fn unparsed(stopped: &ScanError) -> Result<Error, Error> {
    let at = stopped.marker();
    let mark = position(at.line(), at.col() + 1)?;

    if stopped.info() == "while parsing node, found unknown anchor" {
        return Ok(error(
            mark,
            "UnknownAnchor",
            "define the anchor before using its alias",
        ));
    }

    Ok(error(mark, "Parser", stopped.info()))
}

// Copy only after the expanded size and depth are known to fit. An explicit
// work stack avoids recursive traversal even when callers raise the depth cap.
fn expand(root: Id, arena: &[Entry]) -> Node {
    enum Work {
        Visit(Id),
        List(Mark, usize),
        Map(Mark, usize),
    }
    let mut work = vec![Work::Visit(root)];
    let mut values = Vec::new();
    while let Some(step) = work.pop() {
        match step {
            Work::Visit(id) => {
                let entry = &arena[id];
                match &entry.data {
                    Data::Scalar { text, plain } => values.push(Node {
                        mark: entry.mark,
                        value: Value::Scalar {
                            text: text.clone(),
                            plain: *plain,
                        },
                    }),
                    Data::List(items) => {
                        work.push(Work::List(entry.mark, items.len()));
                        work.extend(items.iter().rev().map(|id| Work::Visit(*id)));
                    }
                    Data::Map(items) => {
                        work.push(Work::Map(entry.mark, items.len()));
                        for (key, value) in items.iter().rev() {
                            work.push(Work::Visit(*value));
                            work.push(Work::Visit(*key));
                        }
                    }
                }
            }
            Work::List(mark, count) => {
                let items = values.split_off(values.len() - count);
                values.push(Node {
                    mark,
                    value: Value::List(items),
                });
            }
            Work::Map(mark, count) => {
                let mut children = values.split_off(values.len() - count * 2).into_iter();
                let pairs = (0..count)
                    .map(|_| {
                        (
                            children.next().expect("map key"),
                            children.next().expect("map value"),
                        )
                    })
                    .collect();
                values.push(Node {
                    mark,
                    value: Value::Map(pairs),
                });
            }
        }
    }
    values.pop().expect("one completed document")
}

#[cfg(test)]
mod tests;
