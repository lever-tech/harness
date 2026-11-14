//! Values: immutable bytes named by their SHA-256, and the references that
//! records carry. `docs/contract.md` is the contract.
//!
//! A reference says which bytes, how many, and how its holder reads them. It
//! is small, so a record can hold it, and checkable, so a copy of a session
//! can be verified against its log. The bytes themselves belong to the host.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

/// The most bytes one value holds.
pub const VALUE_LIMIT: u64 = 16 * 1024 * 1024;
/// The most bytes a diagnostic part holds, such as a command's stderr.
pub const DIAGNOSTIC_LIMIT: u64 = 64 * 1024;
/// The most parts one result names besides its value.
pub const PARTS_LIMIT: usize = 16;
/// The most loads one call takes, and the most bytes they hold together.
pub const LOADS_LIMIT: usize = 16;
pub const LOADED_LIMIT: u64 = 64 * 1024 * 1024;
/// The longest slot or part name.
pub(crate) const LABEL_LIMIT: usize = 64;
const MEDIA_LIMIT: usize = 127;

/// The SHA-256 of a value's bytes, as 64 lowercase hex digits. It is the
/// value's whole identity: what `shasum -a 256` prints for the object file.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);

impl Id {
    pub fn of(digest: &[u8; 32]) -> Self {
        Self(crate::digest::hex(digest))
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        let valid = text.len() == 64 && text.bytes().all(digit);

        valid.then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text).ok_or("a value id is 64 lowercase hex digits")
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How the holder of a reference reads the bytes. A fact of the reference,
/// not of the object: the same bytes may be text here and JSON there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Bytes,
    /// One JSON value, exactly as its source wrote it.
    Json,
}

/// A reference to a value.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Ref {
    pub id: Id,
    pub kind: Kind,
    pub bytes: u64,
    /// The media type, when the source declared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    /// The capture stopped early. The bytes are real; they are not the whole.
    #[serde(default, skip_serializing_if = "is_false")]
    pub partial: bool,
    /// The line feeds among the bytes, when the bytes are text: UTF-8 from
    /// the first to the last. Absent, they are something else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

impl Ref {
    pub fn valid(&self) -> bool {
        let media = self.media.as_deref().is_none_or(media_type);

        self.bytes <= VALUE_LIMIT && media && self.lines.is_none_or(|lines| lines <= self.bytes)
    }
}

/// The line feeds of bytes that come in pieces, counted while the bytes are
/// UTF-8: what a reference says of text.
#[derive(Default)]
pub struct Lines {
    lines: u64,
    /// The beginning of a character the last piece ended in.
    held: [u8; 4],
    holds: usize,
    /// Some bytes were not UTF-8: nothing is counted from then on.
    other: bool,
}

impl Lines {
    pub fn take(&mut self, mut bytes: &[u8]) {
        if self.other {
            return;
        }

        // A character one piece began ends in the next, byte by byte.
        while self.holds > 0 {
            let Some((next, rest)) = bytes.split_first() else {
                return;
            };
            self.held[self.holds] = *next;
            self.holds += 1;
            bytes = rest;

            match std::str::from_utf8(&self.held[..self.holds]) {
                Ok(_) => self.holds = 0,
                Err(error) if error.error_len().is_none() => {}
                Err(_) => return self.other = true,
            }
        }

        let whole = match std::str::from_utf8(bytes) {
            Ok(_) => bytes.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => return self.other = true,
        };
        let (text, begun) = bytes.split_at(whole);

        self.held[..begun.len()].copy_from_slice(begun);
        self.holds = begun.len();
        self.lines += text.iter().filter(|byte| **byte == b'\n').count() as u64;
    }

    /// The count, when every byte was text. Bytes that were `cut` short may
    /// end inside a character and be text still.
    pub fn count(&self, cut: bool) -> Option<u64> {
        let text = !self.other && (self.holds == 0 || cut);

        text.then_some(self.lines)
    }
}

/// `type/subtype`, printable and bounded. Parameters are not kept.
fn media_type(text: &str) -> bool {
    let token = |part: &str| {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&byte);

        !part.is_empty() && part.bytes().all(plain)
    };

    match text.split_once('/') {
        Some((kind, subtype)) => text.len() <= MEDIA_LIMIT && token(kind) && token(subtype),
        None => false,
    }
}

/// The name of a slot or a part: short, plain, and safe as a path component
/// sequence. No empty component, no `.` or `..`.
pub(crate) fn label(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
    let component = |part: &str| {
        let dots = part == "." || part == "..";

        !part.is_empty() && !dots && part.bytes().all(plain)
    };

    text.len() <= LABEL_LIMIT && text.split('/').all(component)
}

/// A value of a result besides the primary one: `stderr`, a content block.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub name: String,
    pub value: Ref,
}

/// Whether a result may name these parts: few, each valid, no name twice.
pub(crate) fn valid_parts(parts: &[Part]) -> bool {
    let mut names = BTreeSet::new();
    let each = parts.iter().all(|part| {
        let fresh = names.insert(part.name.as_str());

        fresh && label(&part.name) && part.value.valid()
    });

    parts.len() <= PARTS_LIMIT && each
}

/// One input of a call, frozen: the slot of the target it fills, the name
/// the call gave, and the value that name meant when the call was taken.
/// Nothing that happens to the name later changes what the call gets.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Load {
    pub slot: String,
    pub name: String,
    pub value: Ref,
}

/// Whether a call may take these loads: few, bounded together, each slot
/// filled once.
pub fn valid_loads(loads: &[Load]) -> bool {
    let mut slots = BTreeSet::new();
    let mut total = 0_u64;

    let each = loads.iter().all(|load| {
        let fresh = slots.insert(load.slot.as_str());
        total = total.saturating_add(load.value.bytes);

        fresh && label(&load.slot) && !load.name.is_empty() && load.value.valid()
    });

    loads.len() <= LOADS_LIMIT && each && total <= LOADED_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(byte: u8) -> Id {
        Id::of(&[byte; 32])
    }

    fn value(bytes: u64) -> Ref {
        Ref {
            id: id(7),
            kind: Kind::Bytes,
            bytes,
            media: None,
            partial: false,
            lines: None,
        }
    }

    #[test]
    fn lines_are_counted_across_pieces_while_the_bytes_are_text() {
        let count = |pieces: &[&[u8]], cut: bool| {
            let mut lines = Lines::default();
            pieces.iter().for_each(|piece| lines.take(piece));

            lines.count(cut)
        };
        let text = "a\nжд\n𝄞\n".as_bytes();

        assert_eq!(count(&[], false), Some(0));
        assert_eq!(count(&[text], false), Some(3));

        // However the pieces fall, also inside a character.
        for at in 0..=text.len() {
            let (head, tail) = text.split_at(at);
            assert_eq!(count(&[head, tail], false), Some(3), "{at}");
        }
        let bytes: Vec<&[u8]> = text.chunks(1).collect();
        assert_eq!(count(&bytes, false), Some(3));

        // A character cut short is text only where the bytes were cut.
        let begun = &text[..text.len() - 2];
        assert_eq!(count(&[begun], false), None);
        assert_eq!(count(&[begun], true), Some(2));

        // Bytes that are not UTF-8 are no text, whatever follows.
        assert_eq!(count(&[b"a\n\xff", b"b\n"], true), None);
        assert_eq!(count(&[b"\xe2\x82", b"a"], false), None);
    }

    #[test]
    fn an_id_is_the_lowercase_hex_of_a_digest_and_nothing_else() {
        let id = id(0xab);
        assert_eq!(id.as_str(), "ab".repeat(32));
        assert_eq!(Id::parse(id.as_str()), Some(id));

        assert_eq!(Id::parse(&"AB".repeat(32)), None);
        assert_eq!(Id::parse(&"ab".repeat(31)), None);
        assert_eq!(Id::parse(&"ab".repeat(33)), None);
        assert_eq!(Id::parse(&"zz".repeat(32)), None);
        assert_eq!(Id::parse(""), None);
    }

    #[test]
    fn a_reference_is_written_without_what_it_lacks_and_read_back_equal() {
        let plain = value(3);
        let written = serde_json::to_value(&plain).unwrap();
        assert_eq!(
            written,
            json!({"id": "07".repeat(32), "kind": "bytes", "bytes": 3})
        );
        assert_eq!(serde_json::from_value::<Ref>(written).unwrap(), plain);

        let full = Ref {
            kind: Kind::Json,
            media: Some("application/json".into()),
            partial: true,
            ..value(0)
        };
        let written = serde_json::to_value(&full).unwrap();
        assert_eq!(written["partial"], json!(true));
        assert_eq!(written["media"], json!("application/json"));
        assert_eq!(serde_json::from_value::<Ref>(written).unwrap(), full);
    }

    #[test]
    fn a_malformed_reference_is_refused() {
        let bad_id = json!({"id": "07", "kind": "bytes", "bytes": 3});
        assert!(serde_json::from_value::<Ref>(bad_id).is_err());

        let extra = json!({"id": "07".repeat(32), "kind": "bytes", "bytes": 3, "path": "x"});
        assert!(serde_json::from_value::<Ref>(extra).is_err());

        let kind = json!({"id": "07".repeat(32), "kind": "bundle", "bytes": 3});
        assert!(serde_json::from_value::<Ref>(kind).is_err());
    }

    #[test]
    fn a_value_holds_the_limit_and_not_one_byte_more() {
        assert!(value(0).valid());
        assert!(value(VALUE_LIMIT).valid());
        assert!(!value(VALUE_LIMIT + 1).valid());
    }

    #[test]
    fn a_media_type_is_a_plain_bounded_pair() {
        let with = |media: &str| Ref {
            media: Some(media.into()),
            ..value(1)
        };

        assert!(with("image/png").valid());
        assert!(with("application/vnd.api+json").valid());
        assert!(!with("image").valid());
        assert!(!with("image/").valid());
        assert!(!with("text/plain; charset=utf-8").valid());
        assert!(!with("a/b\n").valid());

        let long = format!("a/{}", "b".repeat(MEDIA_LIMIT - 2));
        assert!(with(&long).valid());
        assert!(!with(&(long + "b")).valid());
    }

    #[test]
    fn a_label_is_short_plain_components() {
        assert!(label("stderr"));
        assert!(label("content/0"));
        assert!(label("a-b_c.d"));

        assert!(!label(""));
        assert!(!label("a//b"));
        assert!(!label("/a"));
        assert!(!label("a/.."));
        assert!(!label("./a"));
        assert!(!label("a b"));
        assert!(!label("é"));

        assert!(label(&"a".repeat(LABEL_LIMIT)));
        assert!(!label(&"a".repeat(LABEL_LIMIT + 1)));
    }

    #[test]
    fn parts_are_few_and_named_once() {
        let part = |name: &str| Part {
            name: name.into(),
            value: value(1),
        };

        assert!(valid_parts(&[]));
        assert!(valid_parts(&[part("stderr"), part("content/0")]));
        assert!(!valid_parts(&[part("stderr"), part("stderr")]));
        assert!(!valid_parts(&[part("../x")]));

        let many = |count: usize| -> Vec<Part> {
            (0..count)
                .map(|index| part(&format!("content/{index}")))
                .collect()
        };
        assert!(valid_parts(&many(PARTS_LIMIT)));
        assert!(!valid_parts(&many(PARTS_LIMIT + 1)));
    }

    #[test]
    fn loads_are_few_bounded_together_and_fill_each_slot_once() {
        let load = |slot: &str, bytes: u64| Load {
            slot: slot.into(),
            name: "x".into(),
            value: value(bytes),
        };

        assert!(valid_loads(&[]));
        assert!(valid_loads(&[load("stdin", 1)]));
        assert!(!valid_loads(&[load("stdin", 1), load("stdin", 1)]));
        assert!(!valid_loads(&[Load {
            name: String::new(),
            ..load("stdin", 1)
        }]));

        let many = |count: usize| -> Vec<Load> {
            (0..count)
                .map(|index| load(&format!("field/{index}"), 1))
                .collect()
        };
        assert!(valid_loads(&many(LOADS_LIMIT)));
        assert!(!valid_loads(&many(LOADS_LIMIT + 1)));

        let full = |last: u64| -> Vec<Load> {
            let mut loads: Vec<Load> = (0..3)
                .map(|index| load(&format!("field/{index}"), VALUE_LIMIT))
                .collect();
            loads.push(load("field/3", last));
            loads
        };
        assert_eq!(4 * VALUE_LIMIT, LOADED_LIMIT);
        assert!(valid_loads(&full(VALUE_LIMIT)));

        let mut over = full(VALUE_LIMIT);
        over.push(load("field/4", 1));
        assert!(!valid_loads(&over));
    }
}
