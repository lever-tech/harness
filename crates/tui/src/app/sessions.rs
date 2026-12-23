//! The sessions a person has: which is on screen, how the others stand,
//! and the ways from one to another.
//!
//! One screen shows one session. Going to another leaves the first as it
//! was, and nothing here tells the owner that a session was looked at
//! unless its end stayed in sight: passing through marks nothing.
use std::ops::Range;

use super::{
    App, Intent,
    menus::{Choice, Stage, StageKind, confirm, item},
    view::View,
};
use crate::menu::{Item, Menu};
use lh_client::{
    protocol::Up,
    record::Seq,
    roster::{Attention, Brief},
};
use lh_core::usage::{Billing, UsageTotal, money_short};
use lh_front::{Line, line::Style, width::columns};
use lh_view::{
    command::Way,
    outline::Block,
    page::{self, Key, lines::Lines},
    roster,
};

/// How many sessions are followed beside the one on screen: coming back
/// to one of them asks the owner for nothing.
const FOLLOWED: usize = 16;

impl App {
    /// Puts `session` on screen. The one that was there stays as it was
    /// left, and is the one before.
    pub(super) fn show(&mut self, session: &str) {
        if session == self.view.session {
            return;
        }

        self.turn(session);
        self.menus.clear();
    }

    /// Puts `session` on screen, under whatever menu is open.
    fn turn(&mut self, session: &str) {
        let held = self.hidden.remove(session);
        let next = held.unwrap_or_else(|| {
            let mut view = View::new(session.into());

            view.composer
                .recalls(self.written.iter().map(|written| written.text.clone()));
            view
        });
        let mut last = std::mem::replace(&mut self.view, next);
        // Only the view on screen reads further back.
        last.fetch = super::view::Fetch::None;
        // What was typed there is saved as the view is left, not when the
        // person stops in the next one.
        last.haste();

        // A session that was deleted is not one to come back to.
        if !std::mem::take(&mut self.orphan) {
            self.leavings += 1;
            last.left = self.leavings;

            self.hidden.insert(last.session.clone(), last);
        }

        self.view.rest(false);
        self.pending.clear();
        self.view.mirror.forget_dwell();
    }

    /// Stops following the sessions left longest ago, while more are
    /// followed than `FOLLOWED`. Each is followed anew when it is shown.
    pub(super) fn rest(&mut self, intents: &mut Vec<Intent>) {
        let mut followed: Vec<&mut View> = (self.hidden.values_mut())
            .filter(|view| view.followed())
            .collect();
        let over = followed.len().saturating_sub(FOLLOWED);

        followed.sort_by_key(|view| view.left);

        for view in followed.into_iter().take(over) {
            view.rest(true);
            intents.push(Intent::Send(Up::Leave {
                session: view.session.clone(),
            }));
        }
    }

    /// The session on screen, or the one the cursor is on in the list.
    fn target(&self, listed: bool) -> Option<String> {
        match (listed, self.menus.last()) {
            (false, _) => Some(self.view.session.clone()),

            (true, Some(stage)) if matches!(stage.kind, StageKind::Sessions) => {
                match stage.menu.chosen() {
                    Some(Choice::Session(session)) => Some(session.clone()),
                    _ => None,
                }
            }

            // The key is the list's: in another menu it does nothing.
            (true, _) => None,
        }
    }

    /// Whether `session` or an agent beneath it holds a draft or staged attachments.
    fn holds_draft(&self, session: &str) -> bool {
        let beneath = format!("{session}/");
        let matches = |id: &str| id == session || id.starts_with(&beneath);
        let in_view = std::iter::once(&self.view)
            .chain(self.hidden.values())
            .any(|view| {
                matches(&view.session)
                    && (!view.composer.is_empty() || !self.tray.staged(&view.session).is_empty())
            });
        in_view || !self.tray.staged(session).is_empty()
    }

    /// Asks for a session to be put away: the one on screen, or the one
    /// the cursor is on in the list, which stays open for the next. When the
    /// session or one of its agents holds an unsent draft, confirms first.
    pub(super) fn archive(&mut self, listed: bool, intents: &mut Vec<Intent>) {
        let Some(session) = self.target(listed) else {
            return;
        };

        if session.contains('/') {
            self.tell(format!(
                "{session}: an agent goes with the session that began it"
            ));
            return;
        }

        if self.holds_draft(&session) {
            let label = self.label(&session);
            let aside = if label == session {
                String::new()
            } else {
                session.clone()
            };

            self.menus.push(confirm(
                "archive",
                &label,
                "archive and discard its unsent draft",
                aside,
                Choice::Archive { session, listed },
            ));
            return;
        }

        self.tag += 1;
        intents.push(Intent::Send(Up::Archive {
            tag: self.tag,
            session,
        }));
    }

    /// The text typed in `session` and given up: it goes to recall as one
    /// nobody sent, before the session that held it is deleted.
    pub(super) fn unsent(&mut self, session: &str, intents: &mut Vec<Intent>) {
        let typed = std::iter::once(&mut self.view)
            .chain(self.hidden.values_mut())
            .find(|view| view.session == session)
            .map(|view| view.composer.text().to_owned())
            .unwrap_or_default();

        self.dropped(session, typed, intents);
    }

    /// Asks for a session, and its agents, to be deleted. A child has no
    /// files of its own here: it goes with the session that began it. A
    /// confirmation stands between the key and the request, mentioning any
    /// unsent draft held under it.
    pub(super) fn delete(&mut self, listed: bool) {
        let Some(session) = self.target(listed) else {
            return;
        };

        if session.contains('/') {
            self.tell(format!(
                "{session}: an agent goes with the session that began it"
            ));
            return;
        }

        let has_draft = self.holds_draft(&session);
        let label = self.label(&session);
        let aside = if label == session {
            String::new()
        } else {
            session.clone()
        };
        let about = if has_draft {
            "delete its files, its agents', and its unsent draft"
        } else {
            "delete its files and its agents'"
        };

        self.menus.push(confirm(
            "delete",
            &label,
            about,
            aside,
            Choice::Delete { session, listed },
        ));
    }

    /// Sessions were deleted: they leave the list. When the one on screen
    /// went, the person is where they were before it, or at the first of
    /// the list, or in a new session when none is left.
    pub(super) fn departed(&mut self, sessions: &[String], intents: &mut Vec<Intent>) {
        // An agent goes with its session, which is the one to name, while
        // its name is still known. What became of the files is the owner's
        // own word, under the tag it was asked by.
        let told = sessions
            .iter()
            .find(|id| !id.contains('/'))
            .map(|id| format!("{} removed from the list", self.label(id)));

        for session in sessions {
            self.briefs.remove(session);
            self.approvals.remove(session);
            self.tray.clear_session(session);
            self.local_reads.clear_session(session);
            for view in self.views() {
                view.deferred.remove(session);
            }

            let held = self.hidden.remove(session).is_some();
            if held || *session == self.view.session {
                intents.push(Intent::Send(Up::Leave {
                    session: session.clone(),
                }));
            }
        }

        if sessions.contains(&self.view.session) && !self.orphan {
            self.orphan = true;
            self.menus
                .retain(|stage| matches!(stage.kind, StageKind::Sessions));

            let listed = lh_client::roster::list(self.briefs.values(), None);
            let first = listed.first().map(|(_, brief)| brief.id.clone());
            let next = self.last_shown().or(first);

            match next {
                Some(next) => self.turn(&next),
                None => self.create(intents),
            }
        }

        if let Some(told) = told {
            self.tell(told);
        }
        self.relist();
    }

    /// The session on screen was put away: show the one before it, or
    /// the first still in the list, or begin a new one when none is left.
    /// The one put away stays on disk and reachable behind it.
    pub(super) fn put_away_shown(&mut self, intents: &mut Vec<Intent>) {
        let previous = self
            .hidden
            .values()
            .filter(|view| {
                self.briefs
                    .get(&view.session)
                    .is_none_or(|brief| !brief.archived)
            })
            .max_by_key(|view| view.left)
            .map(|view| view.session.clone());
        let listed = lh_client::roster::list(self.briefs.values(), None);
        let first = listed.first().map(|(_, brief)| brief.id.clone());

        match previous.or(first) {
            Some(next) => self.turn(&next),
            None => self.create(intents),
        }
    }

    /// Back to the session shown before this one.
    pub(super) fn before(&mut self) {
        match self.last_shown() {
            Some(session) => self.show(&session),
            None => self.tell("no other session was shown yet".into()),
        }
    }

    pub(super) fn last_shown(&self) -> Option<String> {
        self.hidden
            .values()
            .max_by_key(|view| view.left)
            .map(|view| view.session.clone())
    }

    /// Whether `brief` is a descendant of the shown session whose waiting
    /// approval is already surfaced in the shown session's own approval queue.
    pub(super) fn surfaced_descendant_asking(&self, brief: &Brief) -> bool {
        lh_client::approvals::relative_child(&self.view.session, &brief.id).is_some()
            && brief.attention() == Attention::Asking
            && self.approvals.get(&brief.id).is_some()
    }

    /// On to the next session that needs the person, or back to the one
    /// before it, in the order of the list and around its ends. A question
    /// put off in the session arrived at is asked again: they came for it.
    pub(super) fn waiting(&mut self, way: Way) {
        let mut needing: Vec<&Brief> = (self.briefs.values())
            .filter(|brief| {
                brief.attention() < Attention::Running && !self.surfaced_descendant_asking(brief)
            })
            .collect();
        needing.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.id.cmp(&b.id)));

        let count = needing.len();
        let here = needing
            .iter()
            .position(|brief| brief.id == self.view.session);

        // Only this one does, or none.
        if count == usize::from(here.is_some()) {
            if self.view.deferred.is_empty() {
                self.tell("no other session needs you".into());
            } else {
                self.view.deferred.clear();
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
        self.view.deferred.clear();
    }

    /// Asks for a new session on what the person last chose here, or on the
    /// owner's defaults. Nothing is asked first: it is shown once it is made,
    /// and changed there like any other.
    pub(super) fn create(&mut self, intents: &mut Vec<Intent>) {
        self.tag += 1;
        self.creating = Some(self.tag);
        let picks = self.origin.picks.clone();

        intents.push(Intent::Send(Up::Create {
            tag: self.tag,
            profile: picks.profile.unwrap_or_default(),
            directory: self.origin.directory.clone(),
            shells: self.origin.shells.clone(),
            auto: self.origin.auto,
            model: picks.model,
            effort: picks.effort,
            archived: false,
        }));
    }

    /// Asks for the session on screen to be made again beside itself. The
    /// copy is shown once it is made, as a new session is.
    pub(super) fn fork(&mut self, intents: &mut Vec<Intent>) {
        self.tag += 1;
        self.creating = Some(self.tag);

        intents.push(Intent::Send(Up::Fork {
            tag: self.tag,
            session: self.view.session.clone(),
            archived: false,
        }));
    }

    /// The list of sessions, as a stage of the menu. The cursor opens on the
    /// session that is shown, and the branches that hold it open first, so
    /// that it is among the rows the list shows. A session the list does not
    /// hold leaves the list as it was.
    pub(super) fn sessions(&self) -> Stage {
        let items = self.listing();
        let shown = self.view.session.as_str();
        let session_of = |item: &Item<Choice>| match &item.value {
            Choice::Session(id) => Some(id.clone()),
            _ => None,
        };

        let here = items
            .iter()
            .position(|item| session_of(item).as_deref() == Some(shown));
        let ancestors: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                session_of(item).is_some_and(|id| shown.starts_with(&format!("{id}/")))
            })
            .map(|(place, _)| place)
            .collect();

        let mut menu = Menu::new("sessions", items);
        if let Some(place) = here {
            menu.opening(&ancestors);
            menu.opens_on(place);
        }

        Stage {
            menu,
            kind: StageKind::Sessions,
        }
    }

    /// Brings an open list of sessions up to what is known now. The cursor
    /// stays on its session, wherever that has moved.
    pub(super) fn relist(&mut self) {
        let Some(at) = self
            .menus
            .iter()
            .position(|stage| matches!(stage.kind, StageKind::Sessions))
        else {
            return;
        };
        let items = self.listing();

        self.menus[at].menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Session(a), Choice::Session(b)) if a == b),
        );
    }

    /// Every session to list, as `roster::tree` orders and words them:
    /// the whole tree, each with how far beneath its root it stands, so
    /// that what is beneath a session can be closed under it.
    fn listing(&self) -> Vec<Item<Choice>> {
        let rows = roster::tree(
            &self.briefs,
            Some(&self.view.session),
            self.wall(),
            self.listed_profiles(),
        );

        let listed = rows.into_iter().map(|row| {
            let session = Choice::Session(row.id);
            let about = match row.detail.is_empty() {
                true => row.about,
                false => format!("{} · {}", row.about, row.detail),
            };

            item(&row.name, &about, row.aside, session).at(row.depth)
        });
        listed.collect()
    }

    /// Says that the end of the shown session's last turn was looked at,
    /// once it has stayed in sight for a moment.
    pub(super) fn regard(&mut self, now_ms: u64, intents: &mut Vec<Intent>) {
        let in_sight = self.in_sight();
        let Some(up) = self.view.mirror.sample_seen(in_sight, now_ms) else {
            return;
        };

        intents.push(Intent::Send(up));
    }

    /// The end of a turn nobody has looked at that the person can see now:
    /// the history shows its last line, on a surface they are at.
    fn in_sight(&self) -> Option<Seq> {
        let brief = self.briefs.get(&self.view.session)?;
        let seq = brief.ended.as_ref()?.seq;

        let news = matches!(brief.attention(), Attention::Failed | Attention::Unseen)
            && self.view.mirror.seen() < Some(seq);
        let shown = self.view.mirror.history().next() > seq && self.view.outline.at_end();
        let looking = !self.away() && self.lost.is_none() && self.menus.is_empty();

        (news && shown && looking).then_some(seq)
    }

    /// What a session is called: see `roster::label`. Of the one on screen
    /// the view knows it before the list does. The title and what a person is
    /// told of a session are said by this; the border says `border_label`.
    pub fn label(&self, session: &str) -> String {
        let glance = &self.view.mirror.glance;
        let shown = session == self.view.session;
        let opening = glance.opening.as_ref().filter(|_| !session.contains('/'));

        match (shown, &glance.name, opening) {
            (true, Some(name), _) => name.clone(),
            (true, None, Some(opening)) => opening.clone(),
            _ => roster::label(&self.briefs, session),
        }
    }

    /// What the border calls a session: the name it was given, or the part of
    /// its id that tells it from the others. Never the opening of its first
    /// prompt, which is what it said and not what it is called.
    fn border_label(&self, session: &str) -> String {
        let glance = &self.view.mirror.glance;

        if session == self.view.session
            && let Some(name) = &glance.name
        {
            return name.clone();
        }

        match self
            .briefs
            .get(session)
            .and_then(|brief| brief.name.as_deref())
        {
            Some(name) => name.to_owned(),
            None => roster::short(&self.briefs, session).to_owned(),
        }
    }

    /// The blocks of the session shown: its history, every word of it. The
    /// screen lays out less than this while a reply is still arriving.
    pub(super) fn blocks(&self) -> Vec<Block<Key>> {
        let whole = page::Shown::whole(&self.view.mirror);

        page::blocks_at(&self.view.mirror, self.zoom, self.now_ms, &whole)
    }

    /// What those blocks say.
    pub(super) fn content(&self) -> Lines<'_> {
        Lines::new(&self.view.mirror, &self.env)
    }

    /// What those blocks say as far as the screen shows them. What is looked
    /// for is sought on the screen, so a list of what to jump to is cut from
    /// the same cloth: a word the front has not reached yet is no row to
    /// bring into sight, and the stream brings it within a span anyway.
    pub(super) fn shown(&self) -> Lines<'_> {
        self.content().showing(self.view.reveal.shown(self.now_ms))
    }

    /// The way down to the session shown, as the border says it: a mark
    /// for what is further up than its parent, then the parent's id and
    /// name.
    fn above(&self) -> (&'static str, Option<(&str, String)>) {
        let Some((parent, _)) = self.view.session.rsplit_once('/') else {
            return ("", None);
        };
        let further = match parent.contains('/') {
            true => "… › ",
            false => "",
        };

        (further, Some((parent, self.border_label(parent))))
    }

    /// The session above the one shown, where the border names it at
    /// `column`: its name stands after the mark for what is further up, at
    /// the start of the identity's words.
    pub(super) fn parent_at(&self, column: usize) -> Option<String> {
        let (further, parent) = self.above();
        let (id, name) = parent?;
        let words = self.identity_words()?;

        let from = words.start.saturating_add(columns(further));
        let named = from..from + columns(&name);

        named.contains(&column).then(|| id.to_owned())
    }

    /// Where the person is, as the border's last words say it: the mark for
    /// what is further up than the session's parent, then the parent's name
    /// and the session's own. It begins after a space, which the parts before
    /// it end on, and the frame's rule comes after it.
    pub(super) fn identity(&self) -> Line {
        let (further, parent) = self.above();

        let mut crumbs = String::from(" ");
        crumbs.push_str(further);
        if let Some((_, name)) = &parent {
            crumbs.push_str(name);
            crumbs.push_str(" › ");
        }
        crumbs.push_str(&self.border_label(&self.view.session));

        Line::new(Style::Muted, &crumbs)
    }

    /// The columns the identity's words take on the border's row, as the last
    /// screen painted them: where the name stands whole. A name the border
    /// cut is no control, so there is none.
    pub(super) fn identity_words(&self) -> Option<Range<usize>> {
        self.name_words.clone()
    }

    /// What the session and the agents beneath it have cost once any of them
    /// had a price, how many agents of this session run, and how many other
    /// sessions run.
    pub(super) fn tally(&self) -> Tally {
        let session = &self.view.session;
        let beneath = format!("{session}/");
        let own = self.briefs.get(session);
        let (mut running, mut agents) = (0, 0);
        let mut spend = Spend::default();

        for brief in self.briefs.values() {
            if brief.id == *session || brief.id.starts_with(&beneath) {
                spend.add(&brief.usage);

                if brief.id != *session && brief.attention() == Attention::Running {
                    agents += 1;
                }
            } else if brief.parent().is_none() && brief.attention() == Attention::Running {
                running += 1;
            }
        }

        // The shown session before its brief is heard: what the view holds.
        if own.is_none() {
            spend.add(&self.view.mirror.glance.usage);
        }

        Tally {
            money: spend.said(),
            agents,
            running,
        }
    }
}

/// What the tree of the shown session has spent and runs, and what else runs.
pub(super) struct Tally {
    pub(super) money: Option<String>,
    pub(super) agents: usize,
    pub(super) running: usize,
}

/// What a tree of sessions has spent, each under its own billing: a plan's
/// part is no dollars at all, and an estimate stays named as one.
#[derive(Default)]
struct Spend {
    exact: f64,
    estimated: f64,
    exact_count: u64,
    estimated_count: u64,
    unknown: u64,
}

impl Spend {
    fn add(&mut self, usage: &UsageTotal) {
        if usage.billing == Billing::Plan {
            return;
        }
        self.exact += usage.cost_usd;
        self.estimated += usage.estimated_usd;
        self.exact_count += usage.reported + usage.included;
        self.estimated_count += usage.estimated;
        self.unknown += usage.unknown;
    }

    /// The money as one figure, or nothing
    /// when nothing in the tree had a price.
    fn said(&self) -> Option<String> {
        money_short(
            self.exact,
            self.estimated,
            self.exact_count,
            self.estimated_count,
            self.unknown,
        )
    }
}
