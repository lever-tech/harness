//! The sessions a person has: which is on screen, how the others stand,
//! and the ways from one to another.
//!
//! One screen shows one session. Going to another leaves the first as it
//! was, and nothing here tells the owner that a session was looked at
//! unless its end stayed in sight: passing through marks nothing.
use super::{
    App, Intent,
    menus::{Choice, Stage, confirm, item},
    view::View,
};
use crate::{
    command::{Action, Focus, Way},
    menu::{Item, Menu},
    outline::Block,
    page::{self, Key, lines::Lines},
    roster,
};
use lh_core::usage::dollars;
use lh_front::{
    Line,
    line::{Style, token_window, tokens},
    width::columns,
};
use lh_session::{
    protocol::Up,
    record::Seq,
    roster::{Attention, Brief},
};

/// How many sessions are followed beside the one on screen: coming back
/// to one of them asks the owner for nothing.
const FOLLOWED: usize = 16;

/// How long the end of a turn is in sight before it counts as looked at.
const DWELL_MS: u64 = 1_000;

/// How the border begins: a rule and a space, before the rule that fills
/// the rest of it.
const LEAD: &str = "─ ";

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

            view.composer.recalls(self.written.iter().cloned());
            view
        });
        let last = std::mem::replace(&mut self.view, next);

        // A session that was put away is not one to come back to.
        if std::mem::take(&mut self.orphan) {
            self.before = None;
        } else {
            let mut last = last;
            self.leavings += 1;
            last.left = self.leavings;

            self.before = Some(last.session.clone());
            self.hidden.insert(last.session.clone(), last);
        }

        self.view.rest(false);
        self.pending.clear();
        self.regarded = None;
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

            (true, Some(stage)) if stage.sessions => match stage.menu.chosen() {
                Some(Choice::Session(session)) => Some(session.clone()),
                _ => None,
            },

            // The key is the list's: in another menu it does nothing.
            (true, _) => None,
        }
    }

    /// Whether `session` or an agent beneath it holds a draft.
    fn holds_draft(&mut self, session: &str) -> bool {
        let beneath = format!("{session}/");

        self.views().any(|view| {
            (view.session == session || view.session.starts_with(&beneath))
                && !view.composer.is_empty()
        })
    }

    /// Asks for a session to be put away: the one on screen, or the one
    /// the cursor is on in the list, which stays open for the next. A
    /// draft is the person's: a session that holds one is not put away
    /// under it.
    pub(super) fn archive(&mut self, listed: bool, intents: &mut Vec<Intent>) {
        let Some(session) = self.target(listed) else {
            return;
        };

        if self.holds_draft(&session) {
            let label = self.label(&session);

            self.tell(format!("{label} holds a draft: send it or clear it first"));
            return;
        }

        self.tag += 1;
        intents.push(Intent::Send(Up::Archive {
            tag: self.tag,
            session,
        }));
    }

    /// Asks for a session, and its agents, to be deleted. A child has no
    /// files of its own here: it goes with the session that began it. A
    /// draft is the person's, as with putting one away. A confirmation
    /// stands between the key and the request.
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

        if self.holds_draft(&session) {
            let label = self.label(&session);

            self.tell(format!("{label} holds a draft: send it or clear it first"));
            return;
        }

        let label = self.label(&session);
        let aside = if label == session {
            String::new()
        } else {
            session.clone()
        };

        self.menus.push(confirm(
            "delete",
            &label,
            "its files are gone, and its agents' too",
            aside,
            Choice::Delete { session, listed },
        ));
    }

    /// Sessions left the list: put away, or deleted. When the one on
    /// screen went, the person is where they were before it, or at the
    /// first of the list, or in a new session when none is left.
    pub(super) fn departed(
        &mut self,
        sessions: &[String],
        deleted: bool,
        intents: &mut Vec<Intent>,
    ) {
        // An agent goes with its session, which is the one to name, while
        // its name is still known.
        let told = sessions.iter().find(|id| !id.contains('/')).map(|id| {
            let label = self.label(id);

            if deleted {
                format!("deleted {label}: its files are gone")
            } else {
                format!("archived {label}: \"lh restore {id}\" brings it back")
            }
        });

        for session in sessions {
            self.briefs.remove(session);

            let held = self.hidden.remove(session).is_some();
            if held || *session == self.view.session {
                intents.push(Intent::Send(Up::Leave {
                    session: session.clone(),
                }));
            }
        }
        self.before.take_if(|before| sessions.contains(before));

        if sessions.contains(&self.view.session) && !self.orphan {
            self.orphan = true;
            self.menus.retain(|stage| stage.sessions);

            let listed = lh_session::roster::list(self.briefs.values(), None);
            let first = listed.first().map(|(_, brief)| brief.id.clone());
            let next = self.before.clone().or(first);

            match next {
                Some(next) => self.turn(&next),
                None => self.create(String::new(), intents),
            }
        }

        if let Some(told) = told {
            self.tell(told);
        }
        self.relist();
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
        }));
    }

    /// The list of sessions, as a stage of the menu. Its title says what
    /// only this list can do.
    pub(super) fn sessions(&self) -> Stage {
        let archive = Action::Archive { listed: true };
        let title = match self.chord(archive, Focus::Menu) {
            Some(key) => format!("sessions · {key} archives"),
            None => "sessions".into(),
        };

        Stage {
            menu: Menu::new(&title, self.listing()),
            text: None,
            sessions: true,
            search: None,
            held: None,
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

    /// Every session to list, as `roster::rows` orders and words them.
    fn listing(&self) -> Vec<Item<Choice>> {
        let rows = roster::rows(&self.briefs, Some(&self.view.session), self.wall_ms());

        let listed = rows.into_iter().map(|row| {
            let session = Choice::Session(row.id);
            let about = match row.detail.is_empty() {
                true => row.about,
                false => format!("{} · {}", row.about, row.detail),
            };

            item(&row.name, &about, row.aside, session)
        });
        listed.collect()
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
        let looking = self.focused && self.lost.is_none() && self.menus.is_empty();

        (news && shown && looking).then_some(seq)
    }

    /// What a session is called. Of the one on screen the view knows it
    /// before the list does.
    pub(super) fn label(&self, session: &str) -> String {
        let shown = &self.view.mirror.glance.name;

        match shown {
            Some(name) if session == self.view.session => name.clone(),
            _ => roster::label(&self.briefs, session),
        }
    }

    /// How the sessions beneath the one shown stand, in words: empty when
    /// there are none.
    pub(super) fn beneath(&self) -> String {
        let beneath = format!("{}/", self.view.session);

        let each: Vec<String> = (self.briefs.values())
            .filter(|brief| brief.id.starts_with(&beneath))
            .map(|brief| format!("{} {}", &brief.id[beneath.len()..], roster::state(brief)))
            .collect();

        match each.is_empty() {
            true => String::new(),
            false => format!("agents: {}", each.join(" · ")),
        }
    }

    /// The blocks of the session shown: its history, and after it how the
    /// sessions beneath it stood when the screen was last laid out.
    pub(super) fn blocks(&self) -> Vec<Block<Key>> {
        let mut blocks = page::blocks(&self.view.mirror, self.zoom);

        blocks.extend(page::beneath(&self.agents));
        blocks
    }

    /// What those blocks say.
    pub(super) fn content(&self) -> Lines<'_> {
        Lines::new(&self.view.mirror, &self.env).beneath(&self.agents)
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

        (further, Some((parent, self.label(parent))))
    }

    /// The session above the one shown, where the border names it at
    /// `column`.
    pub(super) fn parent_at(&self, column: usize) -> Option<String> {
        let (further, parent) = self.above();
        let (id, name) = parent?;

        let from = columns(LEAD) + columns(further);
        let named = from..from + columns(&name);

        named.contains(&column).then(|| id.to_owned())
    }

    /// Where the person is, as the border begins: the mark for what is
    /// further up than the session's parent, the parent's name and then the
    /// session's own.
    pub(super) fn identity(&self) -> Line {
        let (further, parent) = self.above();

        let mut crumbs = String::from(further);
        if let Some((_, name)) = &parent {
            crumbs.push_str(name);
            crumbs.push_str(" › ");
        }
        crumbs.push_str(&self.label(&self.view.session));

        let mut line = Line::new(Style::Chrome, LEAD);
        line.spans
            .extend(Line::new(Style::Muted, &format!("{crumbs} ")).spans);
        line
    }

    /// The left badge: `identity`, then what `pieces` holds that `room`
    /// columns take whole.
    pub(super) fn left(&self, identity: Line, waiting: usize, room: usize) -> Line {
        let mut line = identity;
        let mut room = room.saturating_sub(columns(&line.text()));

        for (style, text) in self.pieces(waiting) {
            let width = columns(&text);

            if width > room {
                break;
            }
            room -= width;
            line = line.and(style, text);
        }

        line
    }

    /// What the left says after the identity, each whole: what the session
    /// and the agents beneath it have cost once any of them had a price,
    /// how much of the model's window the provider last counted, how many
    /// agents of this session run, and how many other sessions need the
    /// person or run. What is zero is not said.
    fn pieces(&self, waiting: usize) -> Vec<(Style, String)> {
        let session = &self.view.session;
        let beneath = format!("{session}/");
        let own = self.briefs.get(session);
        let (mut running, mut agents) = (0, 0);
        let (mut spent, mut priced) = (0.0, false);

        for brief in self.briefs.values() {
            if brief.id == *session || brief.id.starts_with(&beneath) {
                spent += brief.usage.cost_usd;
                priced |= brief.usage.priced;

                if brief.id != *session && brief.attention() == Attention::Running {
                    agents += 1;
                }
            } else if brief.parent().is_none() && brief.attention() == Attention::Running {
                running += 1;
            }
        }

        // The shown session before its brief is heard: what the view holds.
        if own.is_none() {
            let usage = &self.view.mirror.glance.usage;
            spent += usage.cost_usd;
            priced |= usage.priced;
        }

        let mut said = Vec::new();
        if priced {
            said.push((Style::Muted, format!("· {} ", dollars(spent))));
        }
        if let Some(context) = self.context(own.and_then(|brief| brief.context_tokens)) {
            said.push((Style::Muted, format!("· {context} ")));
        }
        if agents > 0 {
            let agents = page::count(agents, "agent");

            said.push((Style::Muted, format!("· {agents} at work ")));
        }
        if waiting > 0 {
            said.push((Style::Ask, format!("· {waiting} waiting ")));
        }
        if running > 0 {
            said.push((Style::Muted, format!("· {running} running ")));
        }
        said
    }

    /// How much of the model's window the provider last counted as used:
    /// `41k/1M`, or `41k` where the profile states no window.
    fn context(&self, window: Option<u64>) -> Option<String> {
        let usage = self.view.mirror.glance.measured?;
        let counted = usage.prompt_tokens.saturating_add(usage.completion_tokens);

        Some(match window {
            Some(window) => format!("{}/{}", tokens(counted), token_window(window)),
            None => tokens(counted),
        })
    }
}
