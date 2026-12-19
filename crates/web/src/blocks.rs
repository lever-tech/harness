//! What of a session a page shows, as bounded values.
//!
//! The tree a session's records fold to is [`lh_view::page`]'s: one place
//! decides which blocks there are, how deep, and what each says, for a
//! terminal and for a page alike. This says how much of it a page is given:
//! the newest blocks that fit a budget, and whether anything was left out.
//!
//! A page folds, places and styles these itself. It never reads a record, a
//! row of cells or an escape sequence: only a name, a kind, a depth and text
//! that came from the log.
use crate::state::{BlockOut, HeldOut};
use lh_session::{
    client::Mirror,
    history::{Id, Part},
    record::Seq,
};
use lh_view::{
    outline::Shape,
    page::{
        self, Key, Zoom,
        lines::{Env, Held, Lines},
    },
};

/// The most blocks one window holds.
pub const BLOCKS_MOST: usize = 256;

/// The blocks of `mirror` a page renders at `zoom`, of at most `budget` bytes
/// of JSON, and whether any were left out.
pub fn project(
    mirror: &Mirror,
    zoom: Zoom,
    budget: usize,
    utc_offset_seconds: i32,
) -> (Vec<BlockOut>, bool) {
    let env = Env { utc_offset_seconds };
    let plan = page::blocks(mirror, zoom);
    let lines = Lines::new(mirror, &env);

    // The newest blocks fit: what is happening now is what a page shows.
    let start = plan.len().saturating_sub(BLOCKS_MOST);
    let mut cut = start > 0;
    let mut out: Vec<BlockOut> = Vec::new();
    let mut used: usize = 0;

    for block in plan[start..].iter().rev() {
        // What a block holds, as the one tree every surface folds says:
        // plain lines never fold, a leaf folds its text, a group its children.
        let (open, group) = match block.shape {
            Shape::Plain => (false, false),
            Shape::Leaf { open } => (open, false),
            Shape::Group { open } => (open, true),
        };
        let item = BlockOut {
            id: name(&block.key),
            kind: kind(&block.key, &lines),
            head: lines.statement(&block.key),
            text: lines.detail(&block.key),
            carried: lines.carried(&block.key),
            depth: block.depth,
            active: lines.active(&block.key),
            writing: lines.writing(&block.key),
            open,
            group,
            tone: lines.tone(&block.key).into(),
            files: lines.files(&block.key).into_iter().map(file).collect(),
        };
        let size = json_block_size(&item);

        if used.saturating_add(size) > budget {
            cut = true;
            break;
        }
        used += size;
        out.push(item);
    }
    out.reverse();

    (out, cut)
}

/// A file a block holds, as a page names and shows it.
fn file(held: Held<'_>) -> HeldOut {
    match held {
        Held::File(media) => {
            // A page reads a document's size as zero by zero.
            let (width, height) = media.pixels().unwrap_or((0, 0));

            HeldOut {
                sha256: media.sha256().into(),
                bytes: media.bytes() as u64,
                kind: media.kind().mime().into(),
                name: media.filename(),
                width,
                height,
            }
        }
        Held::Output(value) => HeldOut {
            sha256: value.id.as_str().into(),
            bytes: value.bytes,
            kind: value.media.clone().unwrap_or_default(),
            name: "output".into(),
            width: 0,
            height: 0,
        },
    }
}

/// Exact serialized JSON byte length of one [`BlockOut`] plus one byte for its
/// array comma, computed in a single pass. Only files, rare and few, are
/// measured by writing them.
pub(crate) fn json_block_size(block: &BlockOut) -> usize {
    // {"id":,"kind":,"head":,"text":,"depth":} = 40 bytes, plus 1 for comma.
    const FIXED: usize = 40 + 1;
    // ,"active":true = 14 bytes where the block's work is not done.
    const ACTIVE: usize = 14;
    // ,"writing":true = 15 bytes where its head's words are still coming.
    const WRITING: usize = 15;
    // ,"carried":true = 15 bytes when the detail carries the request.
    const CARRIED: usize = 15;
    // ,"open":true = 12 bytes when open is true.
    const OPEN: usize = 12;
    // ,"group":true = 13 bytes when group is true.
    const GROUP: usize = 13;
    // ,"tone": before the word when one is said.
    const TONE: usize = 8;
    // ,"files": before the list when there is one.
    const FILES: usize = 9;

    let files = match block.files.is_empty() {
        true => 0,
        false => serde_json::to_vec(&block.files).map_or(usize::MAX / 2, |list| list.len() + FILES),
    };

    FIXED
        + json_string_size(&block.id)
        + json_string_size(&block.kind)
        + json_string_size(&block.head)
        + json_string_size(&block.text)
        + decimal_digits(block.depth)
        + usize::from(block.active) * ACTIVE
        + usize::from(block.writing) * WRITING
        + usize::from(block.carried) * CARRIED
        + usize::from(block.open) * OPEN
        + usize::from(block.group) * GROUP
        + if block.tone.is_empty() {
            0
        } else {
            json_string_size(&block.tone) + TONE
        }
        + files
}

/// Exact serialized JSON byte length of a UTF-8 string (including quotes).
fn json_string_size(text: &str) -> usize {
    let mut size = 2;

    for byte in text.bytes() {
        size += match byte {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }

    size
}

fn decimal_digits(number: usize) -> usize {
    if number == 0 {
        1
    } else {
        number.ilog10() as usize + 1
    }
}

/// A block's name: the record that made it and which part of the record it
/// is, or what stands for more than one record.
pub(crate) fn name(key: &Key) -> String {
    match key {
        Key::Node(id) => node(id),
        Key::Footer(id) => format!("footer:{}", node(id)),
        Key::Thinking => "thinking".into(),
        Key::Calling => "calling".into(),
        Key::Saying => "saying".into(),
        Key::Queued(id) => format!("queued:{id}"),
        Key::Between(id) => format!("between:{}", node(id)),
    }
}

fn node(id: &Id) -> String {
    let part = match id.part {
        Part::Turn => "turn".to_owned(),
        Part::User => "user".into(),
        Part::Work(index) => format!("work{index}"),
        Part::Thought => "thought".into(),
        Part::Text => "text".into(),
        Part::Call(index) => format!("call{index}"),
        Part::Failure => "failure".into(),
        Part::Edit => "edit".into(),
        Part::Withheld => "withheld".into(),
    };

    format!("{}:{part}", id.seq)
}

/// The record and part a block's name stands for, where the name is one of
/// a single node: the exact inverse of `name(&Key::Node(id))`. A name that
/// stands for more than one record, or for none, is nothing here.
pub(crate) fn named(name: &str) -> Option<Id> {
    let (seq, part) = name.split_once(':')?;
    if part.contains(':') {
        return None;
    }

    Some(Id {
        seq: count(seq)?,
        part: part_of(part)?,
    })
}

/// A number as [`node`] writes it: decimal digits, no sign and no space, and
/// no zero the number does not need.
fn count(text: &str) -> Option<Seq> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }

    text.parse().ok()
}

/// Which part of a record a name's second half is: the words [`node`] writes
/// for a part that has no number, and a numbered one where the number is one
/// it could write.
fn part_of(name: &str) -> Option<Part> {
    match name {
        "turn" => return Some(Part::Turn),
        "user" => return Some(Part::User),
        "thought" => return Some(Part::Thought),
        "text" => return Some(Part::Text),
        "failure" => return Some(Part::Failure),
        "edit" => return Some(Part::Edit),
        "withheld" => return Some(Part::Withheld),
        _ => {}
    }

    if let Some(rest) = name.strip_prefix("work") {
        return index(rest).map(Part::Work);
    }

    let rest = name.strip_prefix("call")?;

    index(rest).map(Part::Call)
}

/// The count a numbered part carries, where the name holds one.
fn index(text: &str) -> Option<u32> {
    count(text).and_then(|number| u32::try_from(number).ok())
}

/// What a block is, in a word a page can act on.
fn kind(key: &Key, lines: &Lines<'_>) -> String {
    match key {
        Key::Footer(_) => "footer".into(),
        Key::Between(_) => "group".into(),
        _ => lines.kind(key).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_of_one_node_reads_back_as_the_id_it_came_from() {
        let id = |seq: Seq, part: Part| Id { seq, part };
        let ids = [
            id(0, Part::Turn),
            id(1, Part::User),
            id(2, Part::Work(0)),
            id(3, Part::Work(7)),
            id(4, Part::Thought),
            id(5, Part::Text),
            id(6, Part::Call(0)),
            id(7, Part::Call(12)),
            id(8, Part::Failure),
            id(9, Part::Edit),
            id(10, Part::Withheld),
            id(Seq::MAX, Part::Work(u32::MAX)),
        ];

        for id in ids {
            let text = name(&Key::Node(id));

            assert_eq!(named(&text), Some(id), "{text}");
        }
    }

    #[test]
    fn a_name_of_more_than_one_node_or_of_none_is_nothing_read_back() {
        let others = [
            "thinking",
            "calling",
            "saying",
            "queued:1",
            "between:1:user",
            "footer:1:turn",
            "",
            "abc:user",
            "+1:user",
            "1:unknown",
            "-1:user",
            " 1:user",
            "1:user ",
            "1:",
            ":user",
            "1:user:2",
            "1:work",
            "1:work01",
            "1:work4294967296",
            "1:callx",
            "1:call+1",
            "01:user",
        ];

        for text in others {
            assert_eq!(named(text), None, "{text}");
        }
    }

    #[test]
    fn json_block_size_matches_serde_json_exactly() {
        let cases = [
            BlockOut {
                id: "0:user".into(),
                kind: "you".into(),
                head: String::new(),
                text: "hello world".into(),
                carried: false,
                depth: 0,
                active: false,
                writing: false,
                open: false,
                group: false,
                tone: String::new(),
                files: Vec::new(),
            },
            BlockOut {
                id: "12:call0".into(),
                kind: "call".into(),
                head: "shell \"echo \\hi\"".into(),
                text: "line1\nline2\r\t\x08\x0c\x00\x1f emoji 🚀 日本語".into(),
                carried: true,
                depth: 123,
                active: true,
                writing: true,
                open: true,
                group: false,
                tone: "fault".into(),
                files: Vec::new(),
            },
            BlockOut {
                id: String::new(),
                kind: String::new(),
                head: String::new(),
                text: String::new(),
                carried: false,
                depth: 9,
                active: false,
                writing: false,
                open: false,
                group: true,
                tone: String::new(),
                files: Vec::new(),
            },
            BlockOut {
                id: "thinking".into(),
                kind: "thought".into(),
                head: "thinking".into(),
                text: "\u{0001}\u{001e}\"".repeat(10),
                carried: true,
                depth: 10,
                active: true,
                writing: true,
                open: true,
                group: true,
                tone: String::new(),
                files: Vec::new(),
            },
            // A tone said is as long as serde writes it, and asks and
            // faults are the two it says. Every pair of the two flags: each
            // is left out when false, and exactly as long as serde writes it
            // when true.
            BlockOut {
                id: "2:work1".into(),
                kind: "work".into(),
                head: "2 calls".into(),
                text: String::new(),
                carried: false,
                depth: 0,
                active: false,
                writing: false,
                open: true,
                group: false,
                tone: String::new(),
                files: Vec::new(),
            },
            BlockOut {
                id: "2:between".into(),
                kind: "group".into(),
                head: "1 call".into(),
                text: String::new(),
                carried: true,
                depth: 1,
                active: false,
                writing: false,
                open: false,
                group: true,
                tone: "ask".into(),
                files: Vec::new(),
            },
            BlockOut {
                id: "9:text".into(),
                kind: "answer".into(),
                head: String::new(),
                text: String::new(),
                carried: false,
                depth: 2,
                active: false,
                writing: false,
                open: true,
                group: true,
                tone: String::new(),
                files: Vec::new(),
            },
            BlockOut {
                id: "9:user".into(),
                kind: "you".into(),
                head: String::new(),
                text: String::new(),
                carried: false,
                depth: 2,
                active: false,
                writing: false,
                open: false,
                group: false,
                tone: String::new(),
                files: Vec::new(),
            },
        ];

        let mut cases = cases;
        let shown = HeldOut {
            sha256: "ab".repeat(32),
            bytes: 812_000,
            kind: "image/png".into(),
            name: "photo \"1\".png".into(),
            width: 1600,
            height: 900,
        };
        let output = HeldOut {
            kind: String::new(),
            name: "output".into(),
            width: 0,
            height: 0,
            ..shown.clone()
        };
        cases[0].files = vec![shown, output];

        for item in &cases {
            let expected = serde_json::to_vec(item).expect("valid json").len() + 1;
            assert_eq!(
                json_block_size(item),
                expected,
                "mismatch for {:?}",
                item.id
            );
        }
    }
}
