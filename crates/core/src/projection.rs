//! Source identities and bounded redacted fragments of the owner's sole fold.
//!
//! I1. One record replaces `History.display` whole, `Record::Edit`; every other
//! record appends or changes nothing. An index changes meaning if and only if
//! an Edit was folded since the reader's window was made.
//! I2. A window's identity is `revision = [incarnation, newest Edit end]`, a
//! value the owner issues in `Head` and `Facts` and a client only adopts from
//! one, never computes.
//! I3. An Edit makes a shown window stale. A view reseeds from the head it is
//! given; it never patches `display` from the Edit itself.
//! I4. A read that names a position either answers from the owner's current
//! fold or is refused with `Reply::Stale(Box<Head>)`, the head that supersedes
//! it. No refusal is an error, so no refusal can reach a display. A read that
//! names no position — `Facts`, `Busy`, `Delegated`, `Head`, `Child`,
//! `Preview` — cannot be refused at all. The `Projection*` names and
//! `RuntimeProtocol` are faults, not refusals: a normal session cannot produce
//! one, and every host shows it.
//! I5. `Fragment` carries both a read's payload and an editor's upload staging,
//! so it keeps `(revision, index, source, offset, bytes, next)`: an upload names
//! the position it writes and is refused exactly like a read.
//!
//! An edit keeps the original sources of Keep entries and assigns embedded New
//! messages their edit slot.
use crate::{
    error::{Error, Result},
    json,
    record::{Dispatch, Header, Settings},
    usage::UsageTotal,
    wire::Recorded,
};
use serde::{Deserialize, Serialize};

/// Decoded payload is deliberately much smaller than a frame: base64 encoding
/// and envelope fields also count against the unchanged 8 MiB transport bound.
pub const FRAGMENT_BYTES: usize = 64 * 1024;
pub const ASSEMBLY_BYTES: usize = 16 * 1024 * 1024;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
    pub start: u64,
    pub end: u64,
    pub slot: u64,
}
#[derive(Clone, Debug)]
pub enum Display {
    Message {
        index: usize,
        source: Source,
    },
    Metadata {
        record: Box<Recorded>,
        source: Source,
    },
}
impl Display {
    pub fn source(&self) -> Source {
        match self {
            Self::Message { source, .. } | Self::Metadata { source, .. } => *source,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Facts {
    pub end: u64,
    pub durable: u64,
    /// `[incarnation, end of the newest Edit]`, as `Head::revision` names it:
    /// the window these facts describe.
    pub revision: [u64; 2],
    pub records: u64,
    pub messages: u64,
    pub used_mcp: bool,
    pub used_agent: bool,
    pub prompts: u64,
    pub header: Option<Header>,
    pub settings: Option<Settings>,
    pub usage: UsageTotal,
    pub warming: UsageTotal,
    pub warm_requests: usize,
    pub turns: u64,
    pub open: bool,
    /// When the newest turn began, as its record's wall clock timed it.
    pub started_ms: Option<u64>,
    pub ended: Option<std::result::Result<crate::record::Outcome, String>>,
    pub children: u64,
    /// First bounded roster page; `Read::Child` names any entry.
    pub child_names: Vec<String>,
    pub completed: Option<u64>,
    pub run: Option<u64>,
    pub endpoint: Option<String>,
    pub current: Option<String>,
    pub activity: Option<String>,
    pub last_assistant: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Child {
    pub name: String,
    pub profile: String,
    pub sent: u64,
    pub dispatch: Option<Dispatch>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Read {
    Facts,
    /// Captured activity; registry adapters answer without creating an owner.
    Busy,
    /// Exact original parent dispatch, including after consumption or Edit.
    Delegated {
        dispatch: Dispatch,
    },
    /// Private, newest-first prompt-label page. Full text stays with Message.
    /// A page names the number of prompts it lists, not the log's length: a new
    /// prompt or an Edit refuses it, and every other append leaves it answerable
    /// with the same ranks.
    Prompts {
        revision: [u64; 2],
        total: u64,
        before: u64,
    },
    /// Private cache/media preview of a proposed frame against the owner's
    /// current fold. It addresses no position in that fold, so it names no
    /// revision: the answer is what the frame would do now. The native owner
    /// validates files; no message store crosses to the caller.
    Preview {
        frame: Box<crate::record::Frame>,
        cost: Option<crate::usage::Cost>,
        media: Vec<crate::media::Kind>,
    },
    /// A bounded display-interval descriptor from this same authoritative fold.
    /// Payload follows through Record; the descriptor itself never clones a tail.
    Head,
    /// The preceding contiguous display interval in the same edit revision.
    Before {
        revision: [u64; 2],
        index: u64,
    },
    /// The next display interval, including the boundary's semantic context.
    After {
        revision: [u64; 2],
        index: u64,
    },
    /// The records and live lines after `cursor`, in the order the session
    /// wrote them, through log length `through`: the `seen` of the status a
    /// view acts on, so what it shows never runs ahead of it. `offset`
    /// continues a record too large for one reply, which then comes in parts.
    Follow {
        cursor: Follow,
        offset: u64,
        through: u64,
    },
    /// A checked line of the existing live source, never a retained reply copy.
    Live {
        source: LiveSource,
        index: u64,
        offset: u64,
    },
    /// A redacted record in the edit-aware display order, not physical order.
    Record {
        revision: [u64; 2],
        index: u64,
        offset: u64,
    },
    /// Private native editor/frame reads use the same bounded transport. They
    /// never expose instructions/provider state to a public browser head.
    Frame {
        revision: [u64; 2],
        offset: u64,
    },
    Message {
        revision: [u64; 2],
        index: u64,
        offset: u64,
    },
    /// One named child, as the fold holds it now. The name is the identity: an
    /// append that sorts before it moves no position, and its own facts are
    /// current, so no captured boundary is named here.
    Child {
        name: String,
    },
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fragment {
    pub revision: [u64; 2],
    pub index: u64,
    pub source: Source,
    pub offset: u64,
    #[serde(with = "fragment_bytes")]
    pub bytes: Vec<u8>,
    pub next: Option<u64>,
}
mod fragment_bytes {
    use super::FRAGMENT_BYTES;
    use serde::{Deserializer, Serializer, de};
    use std::fmt;

    const ENCODED_BYTES: usize = (FRAGMENT_BYTES * 4).div_ceil(3);

    pub(super) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if bytes.len() > FRAGMENT_BYTES {
            return Err(serde::ser::Error::custom(
                "projection fragment exceeds 64 KiB",
            ));
        }
        serializer.serialize_str(&crate::base64::encode(bytes))
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(decoder: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl<'de> de::Visitor<'de> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a URL-safe unpadded base64 fragment")
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Vec<u8>, E> {
                // Reject excessive wire input before the codec allocates decoded storage.
                if text.len() > ENCODED_BYTES {
                    return Err(E::custom("projection fragment exceeds 64 KiB"));
                }
                let bytes = crate::base64::decode(text)
                    .ok_or_else(|| E::custom("invalid projection fragment base64"))?;
                if bytes.len() > FRAGMENT_BYTES {
                    return Err(E::custom("projection fragment exceeds 64 KiB"));
                }
                Ok(bytes)
            }
        }
        decoder.deserialize_str(Bytes)
    }
}
/// Physical provenance of one published live line. Both readers preserve it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LivePosition {
    pub run: u64,
    pub start: u64,
    pub end: u64,
}
/// Immutable prefix of one provisional reply in the runtime's lines of a run.
/// The command connection supplies the incarnation; edits and applied appends
/// fence a replay before it can replace any visible rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSource {
    pub revision: [u64; 2],
    pub at: u64,
    pub run: u64,
    pub start: u64,
    pub through: u64,
    pub records: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveLine {
    pub at: u64,
    pub live: crate::live::Kind,
}
/// Checked cursor shared by native and portable live-prefix materialization.
pub struct LiveSeed {
    pub source: LiveSource,
    index: u64,
    offset: u64,
    assembly: Assembly,
}
impl LiveSeed {
    pub fn new(source: LiveSource) -> Result<Self> {
        if source.start >= source.through {
            return Err(Error::new("ProjectionFragment"));
        }
        Ok(Self {
            index: source.start,
            offset: 0,
            source,
            assembly: Assembly::default(),
        })
    }
    pub fn pending(&self) -> Option<(u64, u64)> {
        (self.index < self.source.through).then_some((self.index, self.offset))
    }
    pub fn push(&mut self, part: Fragment) -> Result<Option<(LivePosition, LiveLine)>> {
        if self.pending() != Some((part.index, part.offset))
            || part.revision != self.source.revision
            || part.source.start != self.index
            || part.source.slot != self.source.run
            || part.source.end <= self.index
            || part.source.end > self.source.through
        {
            return Err(Error::new("ProjectionFragment"));
        }
        let position = LivePosition {
            run: self.source.run,
            start: self.index,
            end: part.source.end,
        };
        let next = part.next;
        let line: Option<LiveLine> = self.assembly.push(part)?;
        match next {
            Some(offset) => self.offset = offset,
            None => {
                self.index = position.end;
                self.offset = 0;
            }
        }
        Ok(line.map(|line| (position, line)))
    }
}

/// Native seed metadata and public descriptor captured at one engine boundary.
/// Private header/settings never need to cross the public Projection wire.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Start {
    pub head: crate::event::Head,
    pub facts: Facts,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Reply {
    Facts(Box<Facts>),
    Delegated(bool),
    Busy(bool),
    Head(Box<crate::event::Head>),
    Start(Box<Start>),
    Fragment(Fragment),
    Child(Child),
    Preview(Preview),
    Prompts(Prompts),
    /// Native views only. The browser never follows, and leaving this out
    /// keeps the log's record decoder out of the Wasm module.
    #[cfg(not(target_arch = "wasm32"))]
    Followed(Box<Followed>),
    /// The owner refuses a fenced read because its window moved: the head
    /// that supersedes it, whole, so the reader reseeds instead of failing.
    /// A refusal is never an error, and this is the only one on the wire.
    Stale(Box<crate::event::Head>),
}

/// One fenced read's answer inside this process: the owner's value, the head
/// that supersedes the caller's window, or a fault. It never crosses the
/// wire: a host reads `Reply::Stale` from the owner and answers
/// [`Answer::Stale`], and `serve` writes the `Reply` a page sees, so the
/// browser keeps one envelope.
#[derive(Clone, Debug)]
pub enum Answer<T> {
    Done(T),
    Stale(Box<crate::event::Head>),
    Fatal(Error),
}
impl<T> Answer<T> {
    /// Feeds a done value on; a refusal is handed back unchanged.
    pub fn then<U>(self, next: impl FnOnce(T) -> Answer<U>) -> Answer<U> {
        match self {
            Self::Done(value) => next(value),
            Self::Stale(head) => Answer::Stale(head),
            Self::Fatal(error) => Answer::Fatal(error),
        }
    }
    /// A refusal carried over to another done type, for the early return of a
    /// read assembled from several answers.
    pub fn refused<U>(self) -> Answer<U> {
        match self {
            Self::Stale(head) => Answer::Stale(head),
            Self::Fatal(error) => Answer::Fatal(error),
            // The caller holds the done value: a refusal is not a value.
            Self::Done(_) => unreachable!("a done answer carries a value"),
        }
    }
    /// The value of a read no fence can refuse, or its fault. An owner only
    /// refuses a fenced read, so a refusal here is a protocol fault.
    pub fn settled(self) -> Result<T> {
        match self {
            Self::Done(value) => Ok(value),
            Self::Fatal(error) => Err(error),
            Self::Stale(_) => Err(Error::new(Error::RUNTIME_PROTOCOL)),
        }
    }
    /// The value, or the fault it carries. A refusal is the moved window the
    /// caller names: an auxiliary read has no head to fold, so it says what
    /// moved instead of showing why.
    pub fn closed(self, moved: &'static str) -> Result<T> {
        match self {
            Self::Done(value) => Ok(value),
            Self::Stale(_) => Err(Error::new(moved)),
            Self::Fatal(error) => Err(error),
        }
    }
}

/// Where a native view has followed a session: the log's length, and how
/// many of the runtime's lines of run `run` it took. `only` keeps it to that
/// one run, whatever else runs later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Follow {
    pub log: u64,
    pub run: u64,
    pub live: u64,
    #[serde(default)]
    pub only: bool,
}
/// One bounded step of following: what comes after the cursor, the cursor
/// after it, and whether more stands ready. `part` is a piece of the next
/// record when it is too large for one reply; `items` is empty then.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Followed {
    pub items: Vec<Item>,
    pub cursor: Follow,
    pub more: bool,
    pub part: Option<Fragment>,
}
/// A record of the log with the length it ends at, or a live line with the
/// log length it was written at and the lines it spans.
// A record is the common item and lives only until it is folded.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "item", rename_all = "snake_case")]
pub enum Item {
    Record {
        end: u64,
        record: crate::record::Record,
    },
    Live {
        at: u64,
        position: LivePosition,
        live: crate::live::Kind,
    },
}
impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Record { end, .. } => write!(f, "Record({end})"),
            Self::Live { at, live, .. } => write!(f, "Live({at}, {live:?})"),
        }
    }
}

/// At most128 labels of at most256 UTF-8 bytes plus an ellipsis each. `first`
/// is their zero-based newest-first rank; `next` is the next exclusive seam.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prompts {
    pub first: u64,
    pub next: Option<u64>,
    pub total: u64,
    pub labels: Vec<String>,
}

/// One validated target frame's effects, not another configuration or fold.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Preview {
    pub fields: Vec<String>,
    pub change: Option<String>,
    pub unsent: usize,
}
impl Preview {
    pub fn note(&self) -> Option<String> {
        self.change
            .as_ref()
            .map(|change| format!("changes {}; {change}", self.fields.join(", ")))
    }
}

/// Encodes only the requested range into retained storage. The writer discards
/// the prefix and stops after one lookahead byte, never creating the complete
/// serialized record before fragmenting it. Byte boundaries may split UTF-8/JSON
/// escapes; only the final bounded decoder assembles them.
pub fn fragment(
    value: &impl Serialize,
    revision: [u64; 2],
    index: u64,
    source: Source,
    offset: u64,
) -> Result<Fragment> {
    struct Slice {
        skip: u64,
        bytes: Vec<u8>,
        more: bool,
    }
    impl std::io::Write for Slice {
        fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
            let skip = self.skip.min(input.len() as u64) as usize;
            self.skip -= skip as u64;
            let tail = &input[skip..];
            let room = FRAGMENT_BYTES - self.bytes.len();
            let count = room.min(tail.len());
            self.bytes.extend_from_slice(&tail[..count]);
            if count < tail.len() {
                self.more = true;
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            Ok(input.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    if offset > ASSEMBLY_BYTES as u64 {
        return Err(Error::new("ProjectionOffset"));
    }
    let mut sink = Slice {
        skip: offset,
        bytes: Vec::with_capacity(FRAGMENT_BYTES),
        more: false,
    };
    let encoded = serde_json::to_writer(&mut sink, value);
    if encoded.is_err() && !sink.more {
        return Err(Error::new("ProjectionEncoding"));
    }
    if sink.skip != 0 {
        return Err(Error::new("ProjectionOffset"));
    }
    let end = offset
        .checked_add(sink.bytes.len() as u64)
        .ok_or(Error::new("ProjectionOffset"))?;
    if end > ASSEMBLY_BYTES as u64 {
        return Err(Error::new("ProjectionLimit"));
    }
    Ok(Fragment {
        revision,
        index,
        source,
        offset,
        bytes: sink.bytes,
        next: sink.more.then_some(end),
    })
}
/// One outstanding assembly, correlated by source/revision/index and exact byte
/// seam. Failure changes nothing; a reset drops it. No unbounded Vec growth.
#[derive(Default)]
pub struct Assembly {
    held: Option<Fragment>,
}
impl Assembly {
    pub fn push<T: serde::de::DeserializeOwned>(&mut self, part: Fragment) -> Result<Option<T>> {
        let end = part.offset.checked_add(part.bytes.len() as u64);
        if part.bytes.len() > FRAGMENT_BYTES
            || end.is_none_or(|end| end > ASSEMBLY_BYTES as u64)
            || part
                .next
                .is_some_and(|n| Some(n) != end || part.bytes.is_empty())
        {
            return Err(Error::new("ProjectionFragment"));
        }
        if let Some(held) = &self.held {
            if part.revision != held.revision
                || part.index != held.index
                || part.source != held.source
                || Some(part.offset) != held.next
            {
                return Err(Error::new("ProjectionFragment"));
            }
            if held.bytes.len() + part.bytes.len() > ASSEMBLY_BYTES {
                return Err(Error::new("ProjectionLimit"));
            }
        } else if part.offset != 0 {
            return Err(Error::new("ProjectionFragment"));
        }
        if part.next.is_none() {
            let decoded = match &mut self.held {
                Some(held) => {
                    let previous = held.bytes.len();
                    // Preserve the exact seam after invalid final JSON, but
                    // never clone a whole decoder buffer just to parse it.
                    held.bytes.reserve_exact(part.bytes.len());
                    held.bytes.extend_from_slice(&part.bytes);
                    match json::parse(&held.bytes) {
                        Ok(value) => value,
                        Err(error) => {
                            held.bytes.truncate(previous);
                            return Err(error);
                        }
                    }
                }
                None => json::parse(&part.bytes)?,
            };
            self.held = None;
            return Ok(Some(decoded));
        }
        match &mut self.held {
            Some(held) => {
                held.bytes.extend(part.bytes);
                held.next = part.next;
            }
            None => self.held = Some(part),
        }
        Ok(None)
    }
}

/// One value whole, with its source and encoded size, from the fragments
/// `read` answers at each offset of `index` in `revision`. A fragment from
/// elsewhere is `ProjectionFragment`.
pub fn assemble<T: serde::de::DeserializeOwned>(
    revision: [u64; 2],
    index: u64,
    mut read: impl FnMut(u64) -> Result<Fragment>,
) -> Result<(T, Source, usize)> {
    let mut assembly = Assembly::default();
    let mut offset = 0;
    loop {
        let part = read(offset)?;
        if (part.revision, part.index, part.offset) != (revision, index, offset) {
            return Err(Error::new("ProjectionFragment"));
        }
        let (source, next) = (part.source, part.next);
        let bytes = offset as usize + part.bytes.len();
        if let Some(value) = assembly.push(part)? {
            return Ok((value, source, bytes));
        }
        offset = next.ok_or(Error::new("ProjectionFragment"))?;
    }
}

/// Exact materialization fence for one captured display interval. The host and
/// portable view share this cursor, so transport chunking cannot skip a source.
pub struct Seed {
    pub head: crate::event::Head,
    index: u64,
    offset: u64,
    assembly: Assembly,
}
impl Seed {
    pub fn new(head: crate::event::Head) -> Result<Self> {
        if head.first > head.records {
            return Err(Error::new("ProjectionHead"));
        }
        Ok(Self {
            index: head.first,
            offset: 0,
            head,
            assembly: Assembly::default(),
        })
    }
    pub fn pending(&self) -> Option<(u64, u64)> {
        (self.index < self.head.records).then_some((self.index, self.offset))
    }
    pub fn push(&mut self, part: Fragment) -> Result<Option<Recorded>> {
        if self.pending() != Some((part.index, part.offset)) || part.revision != self.head.revision
        {
            return Err(Error::new("ProjectionFragment"));
        }
        let next = part.next;
        let record = self.assembly.push(part)?;
        match next {
            Some(offset) => self.offset = offset,
            None => {
                self.index += 1;
                self.offset = 0;
            }
        }
        Ok(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Message, Role},
        wire,
    };
    use serde_json::{Value, json};
    fn wire_fragment(bytes: Value) -> Value {
        json!({
            "revision": [5, 8], "index": 31,
            "source": {"start": 19, "end": 200_019, "slot": 7},
            "offset": 7, "bytes": bytes, "next": null,
        })
    }
    /// The fragment whose base64 bytes are `text`.
    fn read(text: &str) -> serde_json::Result<Fragment> {
        serde_json::from_value(wire_fragment(json!(text)))
    }
    fn source(start: u64, end: u64, slot: u64) -> Source {
        serde_json::from_value(json!({"start": start, "end": end, "slot": slot})).unwrap()
    }
    #[test]
    fn fragment_serde_matches_fixed_base64_vectors_without_changing_metadata() {
        for (bytes, text) in [
            (&b""[..], ""),
            (b"f", "Zg"),
            (b"fo", "Zm8"),
            (b"foo", "Zm9v"),
            (&[0x00, 0xff, 0x80], "AP-A"),
            (&[0xfb, 0xff], "-_8"),
            (&[b'"', 0xc3], "IsM"),
            (&[0xa9, b'"'], "qSI"),
            (&[0xf0, 0x9f], "8J8"),
            (&[0x99, 0x82], "mYI"),
        ] {
            let expected = Fragment {
                revision: [5, 8],
                index: 31,
                source: source(19, 200_019, 7),
                offset: 7,
                bytes: bytes.to_vec(),
                next: None,
            };
            let wire = wire_fragment(json!(text));
            assert_eq!(serde_json::to_value(&expected).unwrap(), wire);
            assert_eq!(serde_json::from_value::<Fragment>(wire).unwrap(), expected);
        }
    }
    #[test]
    fn fragment_serde_rejects_arrays_padding_alphabet_and_noncanonical_bits() {
        for bytes in [
            json!([]),
            json!([0, 255]),
            json!(null),
            json!(0),
            json!(true),
            json!({}),
        ] {
            assert!(serde_json::from_value::<Fragment>(wire_fragment(bytes)).is_err());
        }
        for text in [
            "A", "Zg==", "AA=", "AA+_", "AA/_", "AB", "AAB", "Zh", "Zm9", "AA ", "AA\n", "AA\0",
            "é",
        ] {
            assert!(read(text).is_err(), "{text:?}");
        }
    }
    #[test]
    fn fragment_serde_enforces_decoded_and_encoded_boundaries_before_allocation() {
        // Literal zero-byte vectors cover every final-group length at the limit.
        for (decoded, encoded) in [(65_534, 87_379), (65_535, 87_380), (65_536, 87_382)] {
            let wire = wire_fragment(json!("A".repeat(encoded)));
            let part: Fragment = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(part.bytes, vec![0; decoded]);
            assert_eq!(serde_json::to_value(part).unwrap(), wire);
        }
        for encoded in [87_383, 87_384, 174_764] {
            for character in ["A", "!"] {
                let error = read(&character.repeat(encoded)).unwrap_err().to_string();
                // Even invalid alphabet input hits the size guard before decoding.
                assert!(
                    error.contains("projection fragment exceeds 64 KiB"),
                    "{error}"
                );
            }
        }
        for text in ["A".repeat(87_381), format!("{}B", "A".repeat(87_381))] {
            assert!(read(&text).is_err());
        }
        let mut part = read("").unwrap();
        part.bytes = vec![0; 65_537];
        assert!(serde_json::to_value(part).is_err());
    }
    #[test]
    fn compact_wire_split_utf8_preserves_atomic_assembly_and_every_fence() {
        let part = |text: &str, offset: u64, next: Option<u64>| {
            let mut wire = wire_fragment(json!(text));
            (wire["offset"], wire["next"]) = (json!(offset), json!(next));
            serde_json::from_value::<Fragment>(wire).unwrap()
        };
        // Literal JSON for "é🙂", split within both code points.
        let first = part("IsM", 0, Some(2));
        let middle = part("qfCf", 2, Some(5));
        let last = part("mYIi", 5, None);
        let mut decoder = Assembly::default();
        assert!(decoder.push::<String>(first.clone()).unwrap().is_none());
        for field in 0..12 {
            let mut bad = middle.clone();
            match field {
                0 => bad.revision[0] += 1,
                1 => bad.revision[1] += 1,
                2 => bad.index += 1,
                3 => bad.source.start += 1,
                4 => bad.source.end += 1,
                5 => bad.source.slot += 1,
                6 => bad.offset += 1,
                7 => bad.next = Some(6),
                8 => bad.bytes.clear(),
                9 => bad.bytes = vec![0; FRAGMENT_BYTES + 1],
                10 => bad.offset = u64::MAX,
                _ => bad.offset = ASSEMBLY_BYTES as u64 - 1,
            }
            assert!(decoder.push::<String>(bad).is_err(), "field {field}");
            assert_eq!(decoder.held.as_ref(), Some(&first), "field {field}");
        }
        assert!(decoder.push::<String>(middle).unwrap().is_none());
        let held = decoder.held.clone();
        // Complete UTF-8 but invalid final JSON must not consume the last seam.
        assert!(decoder.push::<String>(part("mYIh", 5, None)).is_err());
        assert_eq!(decoder.held, held);
        assert_eq!(decoder.push::<String>(last).unwrap(), Some("é🙂".into()));
        assert!(decoder.held.is_none());
    }
    #[test]
    fn fragmented_json_keeps_all_utf8_escapes_and_exact_seams() {
        let text = "é😀\u{1b}\n\"\\".repeat(12_000);
        let source = source(19, 200_019, 7);
        let mut decoder = Assembly::default();
        let (mut offset, mut parts) = (0, 0);
        loop {
            let part = fragment(&text, [5, 8], 31, source, offset).unwrap();
            let encoded = serde_json::to_vec(&part).unwrap();
            let part: Fragment = serde_json::from_slice(&encoded).unwrap();
            assert!(part.bytes.len() <= 65_536);
            assert_eq!((part.source, part.offset), (source, offset));
            let next = part.next;
            // A failed fragment does not consume the expected next part.
            if parts == 1 {
                let mut bad = part.clone();
                bad.offset += 1;
                assert!(decoder.push::<String>(bad).is_err());
            }
            parts += 1;
            if next.is_none() {
                let mut bad = part.clone();
                *bad.bytes.last_mut().unwrap() = b'!';
                assert!(decoder.push::<String>(bad).is_err());
            }
            if let Some(decoded) = decoder.push::<String>(part).unwrap() {
                assert_eq!(decoded, text);
                assert!(next.is_none() && parts > 1);
                break;
            }
            offset = next.unwrap();
        }
    }
    #[test]
    fn seed_rejects_stale_parts_without_losing_the_current_exact_seam() {
        let value: Recorded = serde_json::from_value(json!({"type":"message",
            "message":{"role":"assistant","content":"é".repeat(80_000)}}))
        .unwrap();
        let head = crate::Head {
            end: 900_000,
            first: 17,
            records: 18,
            revision: [4, 9],
            ..crate::Head::default()
        };
        let mut seed = Seed::new(head).unwrap();
        let source = source(10, 900_000, 3);
        let mut pieces = 0;
        while let Some((index, offset)) = seed.pending() {
            let part = fragment(&value, [4, 9], index, source, offset).unwrap();
            let mut stale = part.clone();
            stale.revision[1] -= 1;
            assert_eq!(seed.push(stale).unwrap_err().name(), "ProjectionFragment");
            assert_eq!(seed.pending(), Some((index, offset)));
            if let Some(decoded) = seed.push(part).unwrap() {
                assert_eq!(decoded, value);
            }
            pieces += 1;
        }
        assert!(pieces > 1);
        assert_eq!(seed.head.end, 900_000);
        let past = fragment(&value, [4, 9], 18, source, 0).unwrap();
        assert!(seed.push(past).is_err());
    }
    #[test]
    fn changed_sources_and_zero_progress_are_errors_not_exhaustion() {
        let text = "x".repeat(100_000);
        let source = source(1, 100_100, 0);
        let first = fragment(&text, [1, 2], 3, source, 0).unwrap();
        let next = first.next.unwrap();
        let mut decoder = Assembly::default();
        assert!(decoder.push::<String>(first).unwrap().is_none());
        let mut part = fragment(&text, [1, 2], 3, source, next).unwrap();
        part.source.slot = 1;
        let changed = decoder.push::<String>(part).unwrap_err();
        assert_eq!(changed.name(), "ProjectionFragment");
        for (offset, next) in [(0, Some(0)), (u64::MAX, Some(0))] {
            let (revision, index, bytes) = ([1, 2], 3, Vec::new());
            let part = Fragment {
                revision,
                index,
                source,
                offset,
                bytes,
                next,
            };
            assert!(Assembly::default().push::<String>(part).is_err());
        }
    }
    #[test]
    fn borrowing_redaction_cannot_publish_reasoning_or_provider_seals() {
        let mut message = Message::text(Role::Assistant, "visible é\u{1b}".into());
        message.reasoning = Some("private-thinking-sentinel".into());
        let seal = vec![json!({"private":"provider-seal-sentinel"})];
        let replay = crate::conversation::Replay::new(wire::Wire::ChatCompletions, seal);
        message.provider_state = Some(replay);
        let projected = serde_json::to_value(wire::message_record(&message)).unwrap();
        let visible = json!({"type":"message", "message":{
            "role":"assistant", "content":"visible é\u{1b}"
        }});
        assert_eq!(projected, visible);
        let owned = wire::Recorded::Message {
            message: wire::RecordedMessage::from(&message).into_owned(),
        };
        assert_eq!(projected, serde_json::to_value(owned).unwrap());
    }
}
