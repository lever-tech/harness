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
use crate::state::BlockOut;
use lh_session::{
    history::{Id, Part},
    protocol::Mirror,
};
use lh_view::page::{
    self, Key, Zoom,
    lines::{Env, Lines},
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
        let item = BlockOut {
            id: name(&block.key),
            kind: kind(&block.key, &lines),
            head: lines.statement(&block.key),
            text: lines.detail(&block.key),
            depth: block.depth,
            active: lines.active(&block.key),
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

/// Exact serialized JSON byte length of one [`BlockOut`] plus one byte for its
/// array comma, computed in a single pass with zero allocations.
pub(crate) fn json_block_size(block: &BlockOut) -> usize {
    // {"id":,"kind":,"head":,"text":,"depth":} = 40 bytes, plus 1 for comma.
    const FIXED: usize = 40 + 1;
    // ,"active":true = 14 bytes when active is true.
    const ACTIVE: usize = 14;

    FIXED
        + json_string_size(&block.id)
        + json_string_size(&block.kind)
        + json_string_size(&block.head)
        + json_string_size(&block.text)
        + decimal_digits(block.depth)
        + usize::from(block.active) * ACTIVE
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
        Part::Rewind => "rewind".into(),
    };

    format!("{}:{part}", id.seq)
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
    fn json_block_size_matches_serde_json_exactly() {
        let cases = [
            BlockOut {
                id: "0:user".into(),
                kind: "you".into(),
                head: String::new(),
                text: "hello world".into(),
                depth: 0,
                active: false,
            },
            BlockOut {
                id: "12:call0".into(),
                kind: "call".into(),
                head: "shell \"echo \\hi\"".into(),
                text: "line1\nline2\r\t\x08\x0c\x00\x1f emoji 🚀 日本語".into(),
                depth: 123,
                active: true,
            },
            BlockOut {
                id: String::new(),
                kind: String::new(),
                head: String::new(),
                text: String::new(),
                depth: 9,
                active: false,
            },
            BlockOut {
                id: "thinking".into(),
                kind: "thought".into(),
                head: "thinking".into(),
                text: "\u{0001}\u{001e}\"".repeat(10),
                depth: 10,
                active: true,
            },
        ];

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
