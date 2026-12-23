//! Which needs of a session are news, and when one rings.
//!
//! A need is news when a session known to be quiet begins to have it. It
//! rings only after it has stood a moment: one answered at another client, or
//! an end looked at there, reaches nobody twice. Time and whether the person
//! is at the client arrive as values.
use crate::roster;
use lh_client::roster::{Attention, Brief, in_shown_tree};
use lh_front::notify::{Need, Notify, Ring, Sessions, When};
use std::collections::BTreeMap;

/// How long a need stands before it rings: past the time another client takes
/// to say that its person looked.
pub const STANDS_MS: u64 = 1_500;

/// The least time between two rings: many sessions failing together, as when
/// a provider goes down, are one ring and not twenty.
pub const APART_MS: u64 = 4_000;

/// What `brief` needs of the person now, if anything.
pub fn need(brief: &Brief) -> Option<Need> {
    match brief.attention() {
        Attention::Asking => Some(Need::Asks),
        Attention::Failed => Some(Need::Failed),
        Attention::Unseen => Some(Need::Done),
        Attention::Running | Attention::Idle => None,
    }
}

/// The need `new` begins to have, having been `old`. A session not seen
/// before is no news, however it stands, and nor is one that already needed
/// the person: what is put away is news only in the tree on screen.
pub fn began(old: Option<&Brief>, new: &Brief, shown: Option<&str>) -> Option<Need> {
    let quiet = old.is_some_and(|old| need(old).is_none());

    need(new).filter(|_| quiet && in_shown_tree(new, shown))
}

/// The needs that have begun and not rung.
#[derive(Debug, Default)]
pub struct Alerts {
    /// Each session, and when its need has stood long enough: nothing until
    /// the first look after it began, for a page is told of it without a time.
    waiting: BTreeMap<String, Option<u64>>,
    /// No ring before this.
    apart: u64,
}

impl Alerts {
    /// `session` began to need the person.
    pub fn begin(&mut self, session: &str) {
        self.waiting.insert(session.to_owned(), None);
    }

    /// When to look again: at once for a need nobody has looked at yet.
    pub fn due(&self) -> Option<u64> {
        self.waiting
            .values()
            .min()
            .map(|due| due.map_or(0, |due| due.max(self.apart)))
    }

    /// What rings at `now_ms`, once: every need that stood long enough and is
    /// still there, said as one. What is due while the person is here is
    /// dropped, for they see it where they are.
    pub fn ring(
        &mut self,
        now_ms: u64,
        away: bool,
        shown: &str,
        briefs: &BTreeMap<String, Brief>,
        notify: &Notify,
        label: impl Fn(&str) -> String,
    ) -> Option<Ring> {
        self.waiting.retain(|id, at| {
            at.get_or_insert(now_ms.saturating_add(STANDS_MS));
            briefs.get(id).is_some_and(|brief| need(brief).is_some())
        });

        if self.due().is_none_or(|due| now_ms < due) {
            return None;
        }

        let mut due = Vec::new();
        self.waiting.retain(|id, at| {
            let waits = at.is_some_and(|at| at > now_ms);
            if !waits {
                due.push(id.clone());
            }
            waits
        });

        let root = |id: &str| id.split('/').next().unwrap_or(id).to_owned();
        due.retain(|id| {
            let wanted = need(&briefs[id]).is_some_and(|need| notify.on.contains(&need));
            let listed = notify.sessions == Sessions::All || root(id) == root(shown);

            wanted && listed
        });
        due.sort_by_key(|id| briefs[id].rank());

        if due.is_empty() || !(away || notify.when == When::Always) {
            return None;
        }
        self.apart = now_ms.saturating_add(APART_MS);

        let said = |id: &String| (label(id), roster::news(&briefs[id]));

        Some(match due.as_slice() {
            [one] => {
                let (title, body) = said(one);
                Ring {
                    session: Some(one.clone()),
                    title,
                    body,
                }
            }
            many => Ring {
                session: None,
                title: format!("{} sessions need you", many.len()),
                body: many
                    .iter()
                    .map(|id| {
                        let (name, news) = said(id);
                        format!("{name}: {news}")
                    })
                    .collect::<Vec<_>>()
                    .join(" · "),
            },
        })
    }
}
