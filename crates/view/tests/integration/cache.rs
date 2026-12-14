//! Text invalidation must not reset the person's place or fold choices.
use super::common::*;
use lh_session::{history::Part, protocol::Event, record::Record};
use lh_view::{
    outline::{Block, Content, Outline, Shape},
    page::{
        self,
        lines::{Env, Lines},
    },
    paint::paint,
};
use serde_json::json;
use std::{cell::Cell, sync::Arc};

/// Replace a call's policy, retaining its history node and result state.
fn policy(mirror: &mut lh_session::client::Mirror, decision: &str, why: &str) {
    let value = json!({"type": "policy", "tool_call_id": "a", "decision": decision, "why": why});
    let record: Record = serde_json::from_value(value).unwrap();
    mirror.apply(
        Event::Record {
            seq: mirror.history().next(),
            record: Arc::new(record),
        },
        None,
        0,
        0,
    );
}

/// Ask becoming allow/deny, or changing its reason, invalidates both head and open detail.
#[test]
fn policy_content_invalidates_lines() {
    let mut mirror = mirror(vec![started(1), call("shell", json!({"command": "ls"}))]);
    let env = Env::default();
    let key = node(1, Part::Call(0));
    let mut outline = Outline::default();
    outline.toggle(key);
    let mut previous = None;

    for (decision, why, expected, group) in [
        ("ask", "first reason", "needs approval", "▾ 1 call"),
        ("ask", "second reason", "needs approval", "▾ 1 call"),
        ("allow", "allowed", "", "▾ 1 call"),
        ("deny", "refused", "denied", "▾ 1 call · 1 denied"),
    ] {
        policy(&mut mirror, decision, why);
        let blocks = page::blocks(&mirror, page::Zoom::Steps);
        let stamp = blocks.iter().find(|block| block.key == key).unwrap().stamp;
        assert_ne!(previous, Some(stamp));
        previous = Some(stamp);
        let lines = Lines::new(&mirror, &env);
        outline.lay(&blocks, &lines, 40, 4);
        let screen = paint(&outline, 4, &[]);

        // The lone call sits in its group's list: the group head is row 0 and
        // says how the call stands, and the call's own head and open detail
        // are the rows that follow it.
        assert!(screen[0].text().ends_with(group));
        assert!(screen[1].text().ends_with(expected));
        if decision == "allow" {
            assert_eq!(screen[1].text(), "  ▾ ls");
            assert_eq!(screen[2].text(), "");
        } else {
            assert_eq!(screen[2].text(), format!("  │ {why}"));
        }
    }
}

#[derive(Default)]
struct Counted {
    heads: Cell<usize>,
    bodies: Cell<usize>,
    revision: Cell<usize>,
}

impl Content<u8> for Counted {
    type Line = String;

    /// Count header layouts and expose which environment revision was used.
    fn head(&self, key: &u8, _: usize, _mover: bool) -> Vec<String> {
        self.heads.set(self.heads.get() + 1);
        vec![format!("{key} head {}", self.revision.get())]
    }

    /// Count body layouts independently, including remembered open leaves.
    fn body(&self, key: &u8, _: usize) -> Vec<String> {
        self.bodies.set(self.bodies.get() + 1);
        vec![format!("{key} body {}", self.revision.get())]
    }
}

/// Make enough children for a pinned scroll position distinct from either edge.
fn blocks() -> Vec<Block<u8>> {
    let mut blocks = vec![Block {
        key: 0,
        depth: 0,
        shape: Shape::Group { open: false },
        stamp: 0,
    }];
    for key in 1..10 {
        blocks.push(Block {
            key,
            depth: 1,
            shape: Shape::Leaf { open: false },
            stamp: 0,
        });
    }
    blocks
}

/// Invalidation refreshes content without resetting open leaves, groups or the
/// reading place.
#[test]
fn invalidate_preserves_place() {
    let content = Counted::default();
    let blocks = blocks();
    let mut outline = Outline::default();
    outline.toggle(0);
    outline.toggle(1);
    outline.lay(&blocks, &content, 40, 4);
    outline.show(1);
    outline.scroll(2);
    let before = (outline.top(), outline.follows());
    let rows: Vec<_> = outline
        .rows()
        .iter()
        .map(|row| (row.key, row.part))
        .collect();
    assert_eq!((content.heads.get(), content.bodies.get()), (10, 1));
    assert!(!before.1);

    content.revision.set(1);
    outline.invalidate_lines();
    assert_eq!((content.heads.get(), content.bodies.get()), (10, 1));
    outline.lay(&blocks, &content, 40, 4);

    assert_eq!((outline.top(), outline.follows()), before);
    assert_eq!((content.heads.get(), content.bodies.get()), (20, 2));
    let after: Vec<_> = outline
        .rows()
        .iter()
        .map(|row| (row.key, row.part))
        .collect();
    assert_eq!(after, rows);
    assert!(
        outline
            .rows()
            .iter()
            .filter_map(|row| row.line())
            .all(|line| line.ends_with('1'))
    );
}

/// A local-offset change refreshes a cached footer without replacing its outline.
#[test]
fn timezone_invalidates_footer() {
    let mirror = mirror(vec![started(1), done(1)]);
    let blocks = page::blocks(&mirror, page::Zoom::Steps);
    let key = blocks[0].key;
    let mut outline = Outline::default();
    outline.toggle(key);
    let env = Env::default();
    outline.lay(&blocks, &Lines::new(&mirror, &env), 40, 4);
    assert_eq!(paint(&outline, 4, &[])[0].text(), "▾ 0s · 00:00");

    let local = Env {
        utc_offset_seconds: -3600,
    };
    outline.invalidate_lines();
    outline.lay(&blocks, &Lines::new(&mirror, &local), 40, 4);
    let screen = paint(&outline, 4, &[]);
    assert_eq!(screen[0].text(), "▾ 0s · 23:00");
    assert_eq!(screen[1].text(), "│ ended · 1969-12-31 23:00");
}
