//! What a name means, at every point of the log. `docs/contract.md`,
//! section 4.
//!
//! Three kinds of name resolve here. A number is the call with that ordinal:
//! ordinals count every call the session ever made and are never reused. A
//! stored name is whatever the latest result bound to it. An attachment is a
//! file a message of the context carries. Ordinals and bindings are facts of
//! the log, not of the context: an edit keeps both, and a rewind restores the
//! bindings of the record it returns to.
use super::Slot;
use crate::record::{Seq, Source};
use lh_core::{
    conversation::{Message, mounted, number, store_named},
    value::{Load, Part, Ref},
};
use std::collections::BTreeMap;

/// What a name a call gave stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Meaning {
    /// A value the log holds: nothing can change it.
    Value(Ref),
    /// An attachment's file in the session directory. The host freezes it.
    Attachment(String),
    /// A file under a mount, by its spelling. The host freezes it.
    Mounted,
}

/// What an original call produced.
#[derive(Default)]
struct Produced {
    value: Option<Ref>,
    parts: Vec<Part>,
}

enum Change {
    Bind(String, Ref),
    /// A rewind: the bindings are again what they were after this record.
    Restore(Seq),
}

#[derive(Default)]
pub(super) struct Names {
    /// The ordinal the next call gets.
    next: usize,
    /// Every call ever made, by the message that made it and its place there.
    sites: BTreeMap<(Source, usize), usize>,
    /// The current context's calls by ID.
    active: BTreeMap<String, usize>,
    produced: BTreeMap<usize, Produced>,

    /// Every change of a binding, in log order.
    changes: Vec<(Seq, Change)>,
    bound: BTreeMap<String, Ref>,

    /// The current context's attachments by name.
    attachments: BTreeMap<String, String>,
}

impl Names {
    /// Whether the ordinals of `message`'s calls can be given.
    pub(super) fn fits(&self, message: &Message) -> bool {
        self.next.checked_add(message.tool_calls.len()).is_some()
    }

    /// Takes a message the log holds for the first time. Every call gets an
    /// ordinal, whether or not it can run.
    pub(super) fn message(&mut self, source: Source, message: &Message) {
        self.files(message);

        for (index, call) in message.tool_calls.iter().enumerate() {
            self.sites.insert((source, index), self.next);
            self.active.insert(call.id.clone(), self.next);
            self.next += 1;
        }
    }

    /// Takes the result of an original call, written by record `seq`.
    pub(super) fn result(
        &mut self,
        seq: Seq,
        call: &str,
        result: &lh_core::conversation::ToolResult,
    ) {
        let Some(ordinal) = self.active.get(call).copied() else {
            return;
        };

        let produced = Produced {
            value: result.value.clone(),
            parts: result.parts.clone(),
        };
        self.produced.insert(ordinal, produced);

        if let (Some(name), Some(value)) = (&result.bound, &result.value) {
            self.bound.insert(name.clone(), value.clone());
            self.changes
                .push((seq, Change::Bind(name.clone(), value.clone())));
        }
    }

    /// Begins a context an edit made. Ordinals and bindings stay; what the
    /// context's own messages carry is read again.
    pub(super) fn edited(&mut self, slots: &[Slot]) {
        self.active.clear();
        self.attachments.clear();

        for slot in slots {
            self.files(&slot.message);

            for (index, call) in slot.message.tool_calls.iter().enumerate() {
                if let Some(ordinal) = self.sites.get(&(slot.source, index)) {
                    self.active.insert(call.id.clone(), *ordinal);
                }
            }
        }
    }

    /// Begins the context record `seq` rewinds to: the one after record `to`.
    pub(super) fn rewound(&mut self, seq: Seq, to: Seq, slots: &[Slot]) {
        self.bound = self.bindings_at(to);
        self.changes.push((seq, Change::Restore(to)));
        self.edited(slots);
    }

    /// The ordinal of a call of the current context.
    pub(super) fn ordinal(&self, call: &str) -> Option<usize> {
        self.active.get(call).copied()
    }

    /// What `name` means now. `None` when it means nothing: an ordinal that
    /// produced no value, a name never bound, a part a result does not have.
    pub(super) fn meaning(&self, name: &str) -> Option<Meaning> {
        if let Some((ordinal, part)) = name.split_once('/')
            && number(ordinal)
        {
            let produced = self.produced.get(&exact(ordinal)?)?;
            let part = produced.parts.iter().find(|held| held.name == part)?;

            return Some(Meaning::Value(part.value.clone()));
        }

        if number(name) {
            let produced = self.produced.get(&exact(name)?)?;

            return produced.value.clone().map(Meaning::Value);
        }

        if mounted(name).is_some() {
            return Some(Meaning::Mounted);
        }

        if store_named(name)
            && let Some(value) = self.bound.get(name)
        {
            return Some(Meaning::Value(value.clone()));
        }

        let file = self.attachments.get(name)?;
        Some(Meaning::Attachment(file.clone()))
    }

    /// Whether a call may be given `load` now. A name the log binds gives
    /// exactly its value; a file gives whatever bytes the host froze.
    pub(super) fn gives(&self, load: &Load) -> bool {
        match self.meaning(&load.name) {
            Some(Meaning::Value(value)) => value == load.value,
            Some(Meaning::Attachment(_) | Meaning::Mounted) => true,
            None => false,
        }
    }

    /// Every binding as it was after record `seq`.
    pub(super) fn bindings_at(&self, seq: Seq) -> BTreeMap<String, Ref> {
        // Walk back through the rewinds: each one says where the bindings
        // before it came from. Their destinations only decrease.
        let mut spans = Vec::new();
        let mut upto = seq;

        loop {
            let end = self.changes.partition_point(|(at, _)| *at <= upto);
            let restore = (self.changes[..end].iter())
                .rposition(|(_, change)| matches!(change, Change::Restore(_)));

            match restore {
                Some(index) => {
                    spans.push((index + 1, end));

                    let Change::Restore(to) = self.changes[index].1 else {
                        unreachable!("found by its kind");
                    };
                    upto = to;
                }
                None => {
                    spans.push((0, end));
                    break;
                }
            }
        }

        let mut bound = BTreeMap::new();

        for (start, end) in spans.into_iter().rev() {
            for (_, change) in &self.changes[start..end] {
                if let Change::Bind(name, value) = change {
                    bound.insert(name.clone(), value.clone());
                }
            }
        }

        bound
    }

    /// The newest message wins an attachment name; within one message the
    /// first does.
    fn files(&mut self, message: &Message) {
        for file in message.files.iter().rev() {
            if let Some(name) = &file.name {
                self.attachments.insert(name.clone(), file.file());
            }
        }
    }
}

/// The number `text` spells, when it spells it the one plain way: `7`, never
/// `07`.
fn exact(text: &str) -> Option<usize> {
    let ordinal = text.parse::<usize>().ok()?;

    (ordinal.to_string() == text).then_some(ordinal)
}
