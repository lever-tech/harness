//! Pending approvals across the session tree, in stable arrival order.
//!
//! Each session asks about at most one call at a time. Watchers keep the
//! active request per session here so any ancestor — a branch or the root —
//! can review and answer every waiting leaf in its subtree without subscribing
//! to each child.

use crate::protocol::Asked;
use std::collections::BTreeMap;

/// Whether `candidate` is `ancestor` itself or a descendant beneath it.
pub fn in_subtree(ancestor: &str, candidate: &str) -> bool {
    candidate == ancestor
        || candidate
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The relative path of `descendant` beneath `ancestor`, or `None` when they
/// are equal or unrelated.
pub fn relative_child<'a>(ancestor: &str, descendant: &'a str) -> Option<&'a str> {
    descendant
        .strip_prefix(ancestor)
        .and_then(|rest| rest.strip_prefix('/'))
}

/// One session's waiting approval, anchored by when it began waiting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub session: String,
    pub asked: Asked,
    pub order: u64,
}

/// Active approvals known to a watcher, with client-side answer deduplication.
#[derive(Clone, Debug, Default)]
pub struct Approvals {
    entries: BTreeMap<String, Entry>,
    answered: BTreeMap<String, String>,
    next_order: u64,
}

impl Approvals {
    /// Updates the waiting approval for `session`: inserts or refreshes it, or
    /// clears it when `asked` is `None`.
    pub fn set(&mut self, session: String, asked: Option<Asked>) {
        let Some(asked) = asked else {
            self.entries.remove(&session);
            self.answered.remove(&session);
            return;
        };

        let same_call = self
            .entries
            .get(&session)
            .is_some_and(|entry| entry.asked.call.id == asked.call.id);

        if same_call {
            if let Some(entry) = self.entries.get_mut(&session) {
                entry.asked = asked;
            }
            return;
        }

        if self.answered.get(&session) != Some(&asked.call.id) {
            self.answered.remove(&session);
        }

        self.next_order = self.next_order.saturating_add(1);
        let entry = Entry {
            session: session.clone(),
            asked,
            order: self.next_order,
        };
        self.entries.insert(session, entry);
    }

    /// Drops any state held for a session that left the list.
    pub fn remove(&mut self, session: &str) {
        self.entries.remove(session);
        self.answered.remove(session);
    }

    /// Drops every tracked approval (on reconnect or full snapshot replace).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.answered.clear();
    }

    /// Records that this client already answered `call` of `session`, so the
    /// queue advances immediately instead of waiting for the round trip.
    pub fn mark_answered(&mut self, session: impl Into<String>, call: impl Into<String>) {
        self.answered.insert(session.into(), call.into());
    }

    /// Whether this client already sent an answer for `call` of `session`.
    pub fn is_answered(&self, session: &str, call: &str) -> bool {
        self.answered
            .get(session)
            .is_some_and(|answered| answered == call)
    }

    /// Whether any answer sent by this client is still awaiting owner clearance.
    pub fn has_answered(&self) -> bool {
        !self.answered.is_empty()
    }

    /// The waiting approval for `session`, whether or not already answered.
    pub fn get(&self, session: &str) -> Option<&Entry> {
        self.entries.get(session)
    }

    /// Every unanswered approval in `root`'s subtree (`root` and all
    /// descendants), ordered by arrival so a new request never jumps ahead of
    /// the current head.
    pub fn subtree(&self, root: &str) -> Vec<&Entry> {
        let mut items: Vec<&Entry> = self
            .entries
            .values()
            .filter(|entry| {
                in_subtree(root, &entry.session)
                    && !self.is_answered(&entry.session, &entry.asked.call.id)
            })
            .collect();

        items.sort_by(|a, b| {
            a.order
                .cmp(&b.order)
                .then_with(|| a.session.cmp(&b.session))
        });
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::Call;

    fn asked(id: &str, cmd: &str) -> Asked {
        Asked {
            call: Call::shell(id.into(), format!(r#"{{"command":"{cmd}"}}"#)),
            why: "rule asks".into(),
            loads: Vec::new(),
        }
    }

    #[test]
    fn subtree_matching_respects_slash_boundaries() {
        assert!(in_subtree("root", "root"));
        assert!(in_subtree("root", "root/a"));
        assert!(in_subtree("root", "root/a/b"));
        assert!(!in_subtree("root", "root2"));
        assert!(!in_subtree("root", "root2/a"));
        assert!(!in_subtree("root/a", "root"));
        assert!(!in_subtree("root/a", "root/b"));
        assert!(in_subtree("root/a", "root/a/leaf"));

        assert_eq!(relative_child("root", "root"), None);
        assert_eq!(relative_child("root", "root/a"), Some("a"));
        assert_eq!(relative_child("root", "root/a/b"), Some("a/b"));
        assert_eq!(relative_child("root/a", "root/a/b"), Some("b"));
        assert_eq!(relative_child("root", "root2/a"), None);
    }

    #[test]
    fn queue_is_ordered_by_arrival_scoped_to_subtree_and_deduplicates_answers() {
        let mut approvals = Approvals::default();
        approvals.set("root/b/leaf2".into(), Some(asked("c1", "echo 1")));
        approvals.set("root/a/leaf1".into(), Some(asked("c2", "echo 2")));
        approvals.set("other/leaf3".into(), Some(asked("c3", "echo 3")));
        approvals.set("root".into(), Some(asked("c4", "echo 4")));

        let root_ids: Vec<&str> = approvals
            .subtree("root")
            .into_iter()
            .map(|entry| entry.session.as_str())
            .collect();
        assert_eq!(root_ids, ["root/b/leaf2", "root/a/leaf1", "root"]);

        let branch_a: Vec<&str> = approvals
            .subtree("root/a")
            .into_iter()
            .map(|entry| entry.session.as_str())
            .collect();
        assert_eq!(branch_a, ["root/a/leaf1"]);

        // Refreshing the same call keeps its original queue position.
        approvals.set("root/b/leaf2".into(), Some(asked("c1", "echo 1")));
        assert_eq!(approvals.subtree("root")[0].session, "root/b/leaf2");

        // Marking the head answered advances to the next entry immediately.
        approvals.mark_answered("root/b/leaf2", "c1");
        assert!(approvals.has_answered());
        let after: Vec<&str> = approvals
            .subtree("root")
            .into_iter()
            .map(|entry| entry.session.as_str())
            .collect();
        assert_eq!(after, ["root/a/leaf1", "root"]);

        // Clearing via owner update removes both entry and answered mark.
        approvals.set("root/b/leaf2".into(), None);
        assert!(!approvals.has_answered());
        assert!(approvals.get("root/b/leaf2").is_none());

        // A later call in the same session enters at the back of the queue.
        approvals.set("root/b/leaf2".into(), Some(asked("c5", "echo 5")));
        let later: Vec<&str> = approvals
            .subtree("root")
            .into_iter()
            .map(|entry| entry.session.as_str())
            .collect();
        assert_eq!(later, ["root/a/leaf1", "root", "root/b/leaf2"]);
    }
}
