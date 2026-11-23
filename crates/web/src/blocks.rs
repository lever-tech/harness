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

/// The blocks of `mirror` a page renders, of at most `budget` bytes of JSON,
/// and whether any were left out.
pub fn project(mirror: &Mirror, budget: usize, utc_offset_seconds: i32) -> (Vec<BlockOut>, bool) {
    let env = Env { utc_offset_seconds };
    let plan = page::blocks(mirror, Zoom::All);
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
            head: match block.key {
                Key::Calling => "Preparing call".into(),
                _ => lines.statement(&block.key),
            },
            text: lines.detail(&block.key),
            depth: block.depth,
            active: lines.active(&block.key),
        };
        let size = serde_json::to_vec(&item).map_or(0, |bytes| bytes.len() + 1);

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
