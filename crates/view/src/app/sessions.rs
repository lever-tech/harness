//! The sessions a person has: which is on screen, how the others stand,
//! and the ways from one to another.
//!
//! One screen shows one session. Going to another leaves the first as it
//! was, and nothing here tells the owner that a session was looked at
//! unless its end stayed in sight: passing through marks nothing.
use super::{
    App, Intent,
    menus::{Choice, Stage, item},
    view::View,
};
use crate::{
    command::Way,
    menu::{Item, Menu},
};
use lh_core::status::Phase;
use lh_front::{Line, line::Style};
use lh_session::{
    protocol::Up,
    record::{Outcome, Seq},
    roster::{Attention, Brief},
};
use std::{cmp::Reverse, collections::BTreeMap};

/// How long the end of a turn is in sight before it counts as looked at.
const DWELL_MS: u64 = 1_000;

/// How a session stands among the others: see `Brief::rank`.
type Rank = (Attention, Reverse<u64>);

impl App {
    /// Puts `session` on screen. The one that was there stays as it was
    /// left, and is the one before.
    pub(super) fn show(&mut self, session: &str) {
        if session == self.view.session {
            return;
        }

        let held = self.hidden.remove(session);
        let next = held.unwrap_or_else(|| View::new(session.into()));
        let last = std::mem::replace(&mut self.view, next);

        self.before = Some(last.session.clone());
        self.hidden.insert(last.session.clone(), last);

        self.menus.clear();
        self.pending.clear();
        self.regarded = None;
    }

    /// Back to the session shown before this one.
    pub(super) fn before(&mut self) {
        match self.before.clone() {
            Some(session) => self.show(&session),
            None => self.tell("no other session was shown yet".into()),
        }
    }

    /// On to the next session that needs the person, or back to the one
    /// before it, in the order of the list and around its ends. A question
    /// put off in the session arrived at is asked again: they came for it.
    pub(super) fn waiting(&mut self, way: Way) {
        let mut needing: Vec<&Brief> = (self.briefs.values())
            .filter(|brief| brief.attention() < Attention::Running)
            .collect();
        needing.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.id.cmp(&b.id)));

        let count = needing.len();
        let here = needing
            .iter()
            .position(|brief| brief.id == self.view.session);

        // Only this one does, or none.
        if count == usize::from(here.is_some()) {
            if self.view.deferred.take().is_none() {
                self.tell("no other session needs you".into());
            }
            return;
        }

        let to = match (way, here) {
            (Way::On, Some(at)) => (at + 1) % count,
            (Way::Back, Some(at)) => (at + count - 1) % count,
            (Way::On, None) => 0,
            (Way::Back, None) => count - 1,
        };
        let session = needing[to].id.clone();

        self.show(&session);
        self.view.deferred = None;
    }

    /// Asks for a new session of `profile`, or of the owner's default with
    /// none. It is shown once it is made.
    pub(super) fn create(&mut self, profile: String, intents: &mut Vec<Intent>) {
        self.tag += 1;
        self.creating = Some(self.tag);

        intents.push(Intent::Send(Up::Create {
            tag: self.tag,
            profile,
            directory: self.origin.directory.clone(),
            auto: self.origin.auto,
            attended: true,
        }));
    }

    /// The list of sessions, as a stage of the menu.
    pub(super) fn sessions(&self) -> Stage {
        Stage {
            menu: Menu::new("sessions", self.listing()),
            text: None,
            sessions: true,
        }
    }

    /// Brings an open list of sessions up to what is known now. The cursor
    /// stays on its session, wherever that has moved.
    pub(super) fn relist(&mut self) {
        let Some(at) = self.menus.iter().position(|stage| stage.sessions) else {
            return;
        };
        let items = self.listing();

        self.menus[at].menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Session(a), Choice::Session(b)) if a == b),
        );
    }

    /// Every session to list, in order: what needs the person, then what
    /// runs, then the rest by when it was last active. A session stands
    /// right above those beneath it, and where the most pressing of them
    /// puts it. Of another session's agents only those at work or in need
    /// are listed: the rest are found from their parent.
    fn listing(&self) -> Vec<Item<Choice>> {
        let mut ranks: BTreeMap<&str, Rank> = BTreeMap::new();

        for brief in self.briefs.values() {
            let own = brief.rank();
            let mut above = Some(brief.id.as_str());

            while let Some(id) = above {
                let rank = ranks.entry(id).or_insert(own);
                *rank = (*rank).min(own);

                above = id.rsplit_once('/').map(|(parent, _)| parent);
            }
        }

        let tree = root(&self.view.session);
        let mut listed: Vec<&Brief> = (self.briefs.values())
            .filter(|brief| {
                let quiet = ranks[brief.id.as_str()].0 == Attention::Idle;

                brief.parent().is_none() || root(&brief.id) == tree || !quiet
            })
            .collect();
        listed.sort_by_cached_key(|brief| path(&ranks, brief));

        let row = |brief: &Brief| {
            let depth = brief.id.matches('/').count();
            let name = format!("{}{}", "  ".repeat(depth), self.label(&brief.id));

            let unseen = matches!(brief.attention(), Attention::Failed | Attention::Unseen)
                && brief.fault.is_none();
            let here = (brief.id == self.view.session).then_some("here");
            let about: Vec<&str> = [here, Some(state(brief)), unseen.then_some("unseen")]
                .into_iter()
                .flatten()
                .collect();

            // How long it has run, or has been at rest.
            let now = self.origin.started_unix_ms.saturating_add(self.now_ms);
            let since = since(now.saturating_sub(brief.active_ms));
            let aside = match brief.name {
                Some(_) => format!("{} · {since}", self.short(&brief.id)),
                None => since,
            };

            item(
                &name,
                &about.join(" · "),
                aside,
                Choice::Session(brief.id.clone()),
            )
        };

        listed.into_iter().map(row).collect()
    }

    /// Says that the end of the shown session's last turn was looked at,
    /// once it has stayed in sight for a moment.
    pub(super) fn regard(&mut self, now_ms: u64, intents: &mut Vec<Intent>) {
        let Some(seq) = self.in_sight() else {
            self.regarded = None;
            return;
        };

        match self.regarded {
            Some((same, since)) if same == seq => {
                if now_ms >= since.saturating_add(DWELL_MS) {
                    self.regarded = None;
                    self.view.seen = Some(seq);

                    intents.push(Intent::Send(Up::Seen {
                        session: self.view.session.clone(),
                        seq,
                    }));
                }
            }

            _ => self.regarded = Some((seq, now_ms)),
        }
    }

    /// When an end in sight will have been looked at.
    pub(super) fn regarded_at(&self) -> Option<u64> {
        let (_, since) = self.regarded?;

        Some(since.saturating_add(DWELL_MS))
    }

    /// The end of a turn nobody has looked at that the person can see now:
    /// the history shows its last line, on a surface they are at.
    fn in_sight(&self) -> Option<Seq> {
        let brief = self.briefs.get(&self.view.session)?;
        let seq = brief.ended.as_ref()?.seq;

        let news = matches!(brief.attention(), Attention::Failed | Attention::Unseen)
            && self.view.seen < Some(seq);
        let shown = self.view.mirror.history().next() > seq && self.view.outline.follows();
        let looking = self.focused && !self.lost && self.menus.is_empty();

        (news && shown && looking).then_some(seq)
    }

    /// What a session is called: its name, or as much of its id as tells
    /// it from the others.
    pub(super) fn label(&self, session: &str) -> String {
        let name = match session == self.view.session {
            true => self.view.mirror.glance.name.as_ref(),
            false => self
                .briefs
                .get(session)
                .and_then(|brief| brief.name.as_ref()),
        };

        name.cloned()
            .unwrap_or_else(|| self.short(session).to_owned())
    }

    /// A session's id as it is shown: an agent's own part of it, and of
    /// any other the first six symbols, or more where two begin alike.
    fn short<'a>(&self, session: &'a str) -> &'a str {
        if let Some((_, own)) = session.rsplit_once('/') {
            return own;
        }

        let alone = |begins: &str| {
            let mut others = self.briefs.keys().filter(|id| *id != session);

            !others.any(|id| id.starts_with(begins))
        };
        let ends = (6..session.len()).filter(|end| session.is_char_boundary(*end));

        ends.map(|end| &session[..end])
            .find(|begins| alone(begins))
            .unwrap_or(session)
    }

    /// What the draft's border says at its left: where the person is, and
    /// how many other sessions need them or run. What is zero is not said.
    pub(super) fn place(&self) -> Line {
        let session = &self.view.session;
        let ends = session.match_indices('/').map(|(at, _)| at);
        let above: Vec<&str> = ends.map(|end| &session[..end]).collect();

        // The parent is named, and those above it are only said to be.
        let mut crumbs = String::new();
        if above.len() > 1 {
            crumbs.push_str("… › ");
        }
        if let Some(parent) = above.last() {
            crumbs.push_str(&self.label(parent));
            crumbs.push_str(" › ");
        }
        crumbs.push_str(&self.label(session));

        let others = || self.briefs.values().filter(|brief| brief.id != *session);
        let waiting = others()
            .filter(|brief| brief.attention() < Attention::Running)
            .count();
        let running = others()
            .filter(|brief| brief.parent().is_none() && brief.attention() == Attention::Running)
            .count();

        let mut line = Line::new(Style::Secondary, &format!("─ {crumbs} "));
        if waiting > 0 {
            line = line.and(Style::Accent, format!("· {waiting} waiting "));
        }
        if running > 0 {
            line = line.and(Style::Secondary, format!("· {running} running "));
        }
        line
    }
}

/// How a session stands, in a word or two.
pub(super) fn state(brief: &Brief) -> &'static str {
    match (&brief.fault, brief.phase, &brief.ended) {
        (Some(_), _, _) => "failed",

        (None, Some(Phase::Approval), _) => "asks you",
        (None, Some(phase), _) => phase.label(),

        (None, None, Some(ended)) => match ended.outcome {
            Outcome::Completed => "done",
            Outcome::ApprovalRequired => "needs approval",
            Outcome::Cancelled => "stopped",
            Outcome::Failed => "failed",
        },

        (None, None, None) => "idle",
    }
}

/// A length of time as the list says it: to the minute, the hour, the day.
fn since(ms: u64) -> String {
    let minutes = ms / 60_000;

    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..2_880 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1_440),
    }
}

/// The session a person began, of which `session` is one or an agent.
fn root(session: &str) -> &str {
    session.split('/').next().unwrap_or(session)
}

/// What a session is sorted by: how each session from its root down to it
/// stands, with the id that tells apart two that stand alike.
fn path<'a>(ranks: &BTreeMap<&str, Rank>, brief: &'a Brief) -> Vec<(Rank, &'a str)> {
    let ends = brief.id.match_indices('/').map(|(at, _)| at);

    ends.chain([brief.id.len()])
        .map(|end| {
            let id = &brief.id[..end];

            (ranks[id], id)
        })
        .collect()
}
