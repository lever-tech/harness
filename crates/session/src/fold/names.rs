//! What a name means, at every point of the log.
//!
//! Four kinds of name resolve here. A number is the call with that ordinal:
//! ordinals count every call the session ever made and are never reused. A
//! stored name is whatever the latest result bound to it. An attachment is a
//! file a message of the log carried. `/` is the list of them all, as
//! it is now. Ordinals, stored bindings, and attachment bindings are facts of
//! the log, not of the context: an edit or compaction keeps them, and a rewind
//! restores the bindings of the record it returns to.
use super::Slot;
use lh_client::record::{Seq, Source};
use lh_core::{
    conversation::{CHAT, LOG, Message, ROOT, chat, listed, mounted, number, store_named},
    media::Media,
    text,
    value::{Load, Part, Ref},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

/// The most lines a list of what `load` can name has: the oldest numbers
/// are left out past it.
const LISTED: usize = 256;
/// The most bytes a line says of the call that made a value.
const MADE_BY: usize = 96;

/// What a name a call gave stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Meaning {
    /// A value the log holds: nothing can change it.
    Value(Ref),
    /// An attachment in `objects/` whose size exceeds `VALUE_LIMIT`.
    Oversized(u64),
    /// A file under a mount, or a directory's list, by its spelling. The
    /// host freezes it.
    Mounted,
    /// The list of everything `load` can name. The host freezes its text.
    Listing,
    /// The session's own JSONL log (`/log`). The host snapshots it.
    Log,
    /// The chat (`/chat`), or the turn of it with this number (`/chat/N`).
    /// The session makes its text.
    Chat(Option<u64>),
}

/// What an original call produced.
#[derive(Default)]
struct Produced {
    value: Option<Ref>,
    parts: Vec<Part>,
}

enum Change {
    Bind(String, Ref),
    Attach(String, Media),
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
    /// What each call asked for, cut short: its tool and its arguments.
    made: BTreeMap<usize, String>,

    /// Every change of a binding, in log order.
    changes: Vec<(Seq, Change)>,
    bound: BTreeMap<String, Ref>,

    /// Every loadable attachment bound by the log, by name.
    attachments: BTreeMap<String, Media>,
}

impl Names {
    /// Whether the ordinals of `message`'s calls can be given.
    pub(super) fn fits(&self, message: &Message) -> bool {
        self.next.checked_add(message.tool_calls().len()).is_some()
    }

    /// Takes a message the log holds for the first time. Every call gets an
    /// ordinal, whether or not it can run.
    pub(super) fn message(&mut self, source: Source, message: &Message) {
        self.files(source.seq, message);

        for (index, call) in message.tool_calls().iter().enumerate() {
            let arguments = text::prefix(&call.function.arguments, MADE_BY);
            let made = format!("{} {arguments}", call.function.name);

            self.sites.insert((source, index), self.next);
            self.active.insert(call.id.clone(), self.next);
            self.made.insert(self.next, text::escape(&made, &[]));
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

    /// Binds a value a completion record stored, as a durable event of the log.
    pub(super) fn bound(&mut self, seq: Seq, name: &str, value: Ref) {
        self.bound.insert(name.to_owned(), value.clone());
        self.changes
            .push((seq, Change::Bind(name.to_owned(), value)));
    }

    /// Begins a context an edit made. Ordinals, stored bindings, and
    /// attachment bindings stay; any newly written messages also bind their
    /// loadable attachments.
    pub(super) fn edited(&mut self, seq: Seq, slots: &[Slot]) {
        self.active.clear();

        for slot in slots {
            if slot.source.seq == seq {
                self.files(seq, &slot.message);
            }

            for (index, call) in slot.message.tool_calls().iter().enumerate() {
                if let Some(ordinal) = self.sites.get(&(slot.source, index)) {
                    self.active.insert(call.id.clone(), *ordinal);
                }
            }
        }
    }

    /// Begins the context record `seq` rewinds to: the one after record `to`.
    pub(super) fn rewound(&mut self, seq: Seq, to: Seq, slots: &[Slot]) {
        let (bound, attachments) = self.state_at(to);
        self.bound = bound;
        self.attachments = attachments;
        self.changes.push((seq, Change::Restore(to)));
        self.edited(seq, slots);
    }

    /// The ordinal of the call the message `source` made at `index`.
    pub(super) fn site(&self, source: Source, index: usize) -> Option<usize> {
        self.sites.get(&(source, index)).copied()
    }

    /// The ordinal of a call of the current context.
    pub(super) fn ordinal(&self, call: &str) -> Option<usize> {
        self.active.get(call).copied()
    }

    /// What `name` means now. `None` when it means nothing: an ordinal that
    /// produced no value, a name never bound, a part a result does not have.
    pub(super) fn meaning(&self, name: &str) -> Option<Meaning> {
        if name == ROOT {
            return Some(Meaning::Listing);
        }

        if name == LOG {
            return Some(Meaning::Log);
        }

        if let Some(turn) = chat(name) {
            return Some(Meaning::Chat(turn));
        }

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

        if mounted(name).is_some() || listed(name).is_some() {
            return Some(Meaning::Mounted);
        }

        if store_named(name)
            && let Some(value) = self.bound.get(name)
        {
            return Some(Meaning::Value(value.clone()));
        }

        let file = self.attachments.get(name)?;
        match file.value_ref() {
            Some(value) => Some(Meaning::Value(value)),
            None => Some(Meaning::Oversized(file.bytes() as u64)),
        }
    }

    /// Whether a call may be given `load` now. A name the log binds gives
    /// exactly its value; a file gives whatever bytes the host froze.
    pub(super) fn gives(&self, load: &Load) -> bool {
        match self.meaning(&load.name) {
            Some(Meaning::Value(value)) => value == load.value,
            Some(Meaning::Mounted | Meaning::Listing | Meaning::Log | Meaning::Chat(_)) => true,
            Some(Meaning::Oversized(_)) | None => false,
        }
    }

    /// Everything `load` can name now, a line each: the outputs by their
    /// numbers, the oldest first, then the stored names, the attachments
    /// and `mounts`. A value's line says what a reader needs to choose how
    /// to read it: its size, its lines if it is text, and the call it is of.
    ///
    /// A name in `refused` holds nothing: a call of the reply was to store it
    /// and did not, so the log's older value under it is not offered.
    pub(super) fn listing(&self, mounts: &[&str], refused: &BTreeSet<String>) -> String {
        let mut rows = Vec::new();

        for (ordinal, produced) in &self.produced {
            let made = self.made.get(ordinal).map_or("", String::as_str);

            if let Some(value) = &produced.value {
                rows.push(format!("{ordinal}  {}  {made}", size(value)));
            }

            for part in &produced.parts {
                rows.push(format!("{ordinal}/{}  {}", part.name, size(&part.value)));
            }
        }

        for (name, value) in &self.bound {
            if refused.contains(name) {
                continue;
            }

            rows.push(format!("{name}  {}", size(value)));
        }

        rows.extend(
            self.attachments
                .iter()
                .filter(|(name, file)| {
                    store_named(name)
                        && !self.bound.contains_key(name.as_str())
                        && file.value_ref().is_some()
                })
                .map(|(name, _)| format!("{name}  attachment")),
        );
        rows.extend(mounts.iter().map(|mount| format!("{mount}/")));
        rows.push(format!(
            "{CHAT}  the conversation, cut to fit; {CHAT}/N  turn N whole"
        ));
        rows.push(format!("{LOG}  session log (JSONL)"));

        let older = rows.len().saturating_sub(LISTED);
        let mut list = String::new();

        if older > 0 {
            let _ = writeln!(list, "({older} older are not listed)");
        }

        for row in &rows[older..] {
            let _ = writeln!(list, "{row}");
        }

        list
    }

    /// Every binding as it was after record `seq`.
    pub(super) fn bindings_at(&self, seq: Seq) -> BTreeMap<String, Ref> {
        self.state_at(seq).0
    }

    /// Every stored binding and attachment binding as they were after record `seq`.
    fn state_at(&self, seq: Seq) -> (BTreeMap<String, Ref>, BTreeMap<String, Media>) {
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
        let mut attachments = BTreeMap::new();

        for (start, end) in spans.into_iter().rev() {
            for (_, change) in &self.changes[start..end] {
                match change {
                    Change::Bind(name, value) => {
                        bound.insert(name.clone(), value.clone());
                    }
                    Change::Attach(name, file) => {
                        attachments.insert(name.clone(), file.clone());
                    }
                    Change::Restore(_) => {}
                }
            }
        }

        (bound, attachments)
    }

    /// The newest message wins an attachment name; within one message the
    /// first does. Only loadable names are bound so `/` never advertises a
    /// name `load` cannot read.
    fn files(&mut self, seq: Seq, message: &Message) {
        for file in message.files().iter().rev() {
            if let Some(name) = file.name()
                && store_named(name)
            {
                self.attachments.insert(name.to_owned(), file.clone());
                self.changes
                    .push((seq, Change::Attach(name.to_owned(), file.clone())));
            }
        }
    }
}

/// What a list says of a value: how much it is, and how it reads.
fn size(value: &Ref) -> String {
    let count = |count: u64, word: &str| match count {
        1 => format!("1 {word}"),
        _ => format!("{count} {word}s"),
    };
    let mut size = count(value.bytes, "byte");

    match (value.lines, &value.media) {
        (_, Some(media)) => size += &format!(", {media}"),
        (Some(lines), None) => size += &format!(", {}", count(lines, "line")),
        (None, None) => size += ", not text",
    }

    if value.partial {
        size += ", partial";
    }

    size
}

/// The number `text` spells, when it spells it the one plain way: `7`, never
/// `07`.
fn exact(text: &str) -> Option<usize> {
    let ordinal = text.parse::<usize>().ok()?;

    (ordinal.to_string() == text).then_some(ordinal)
}
