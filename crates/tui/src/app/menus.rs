//! What the app lists in the menu, and what it does with the choice.
//!
//! A chosen command that needs something opens the next stage on top of the
//! one it was chosen in, so going back is one stage at a time. One that
//! needs nothing more runs, and the menu is gone.
use super::{App, Intent, along, recall, spelling::Misspelled};
use crate::{
    composer::{self, Chord},
    menu::{Item, Menu, Reading},
};
use lh_client::stats::{fmt_age, fmt_count, fmt_ms, fmt_number, fmt_rate};
use lh_client::{
    history::{Id, Node},
    protocol::Up,
    record::Seq,
    timeline::What,
};
use lh_core::tool::Builtin;
use lh_core::{
    argv::Shell,
    model::Effort,
    policy::Approval,
    record::{AGENT_MAX_LIMIT, Switch},
};
use lh_front::keys::{Code, Key};
use lh_view::{
    ask::{AgentSetting, Back, OWN, Standing},
    command::{Action, Argument, COMMANDS, Command, Focus},
    page,
    settings::Change,
};
use std::collections::BTreeSet;

pub(super) struct Stage {
    pub(super) menu: Menu<Choice>,
    pub(super) kind: StageKind,
}

pub(super) enum StageKind {
    List,
    /// It lists where the conversation can stand, and grows as the log is
    /// read back.
    Timeline,
    /// The command palette opened by typing `/` on an empty draft.
    SlashPalette,
    /// The command that what is typed is for, when the text is the choice.
    Text(Action),
    /// A denial note bound to the specific waiting approval that opened it.
    Explain {
        session: String,
        call: String,
    },
    /// It lists files of a mount to send along with the prompt, as `@`
    /// typed in the draft asks for one.
    Load,
    /// It lists the sessions, and is kept up to what is known of them.
    Sessions,
    /// It lists the session's lines, from `listed` on: see `search`.
    Search {
        listed: Seq,
    },
    /// It lists what the session holds of this tool, each as it is now,
    /// and stays open for the next one to turn.
    Held(Builtin),
    /// The sub-agent settings and profiles held for this conversation.
    Agent,
    /// The models sub-agents may run on.
    AgentModel,
    /// The efforts sub-agents may run at.
    AgentEffort,
    /// A free-text running cap for sub-agents.
    AgentMax,
    /// It lists staged attachments of the shown session to remove.
    Detach,
}

#[derive(Clone)]
pub(super) enum Choice {
    /// A row that only informs, such as in help: pressing Enter does nothing.
    None,
    Run(&'static Command),
    Effort(Effort),
    Session(String),
    /// Line `line` of what the block `key` holds.
    Line {
        key: page::Key,
        line: usize,
    },
    /// This profile, for what the stage asks one for: a new session, or
    /// the session shown.
    Profile(String),
    /// This model of the owner's configuration, or the profile's own (empty).
    Model(String),
    /// This shell of the session, to run where what is typed says.
    Shell(String),
    /// This server or profile, turned the other way.
    Switch(Switch),
    /// One of the sub-agent settings to change.
    AgentSetting(AgentSetting),
    /// A sub-agent effort override, or the profile's own (none).
    AgentEffort(Option<Effort>),
    /// This file of a mount, to send along.
    File(String),
    /// A staged attachment name to insert as plain text into the draft.
    Attached(String),
    /// Remove the staged attachment at this slot.
    DetachSlot(u64),
    /// Remove all staged attachments of the shown session.
    DetachAll,
    /// This text, into the draft.
    Text(std::sync::Arc<str>),
    /// This word in place of the misspelled one.
    Correct {
        wrong: Misspelled,
        with: String,
    },
    /// The misspelled word, among the person's own from now on.
    Learn(String),
    /// Put this session away, from the list or the screen.
    Archive {
        session: String,
        listed: bool,
    },
    /// Delete this session, and its agents, from the list or the screen.
    Delete {
        session: String,
        listed: bool,
    },
    /// Stand the conversation at the point of the timeline this record
    /// names: a prompt that stood there comes back to be sent again.
    Point {
        to: Seq,
    },
}

pub(super) fn item(name: &str, about: &str, aside: String, value: Choice) -> Item<Choice> {
    Item {
        name: name.into(),
        about: about.into(),
        aside,
        depth: 0,
        value,
    }
}

/// The keys the draft answers itself, as help lists them: what a terminal can
/// tell apart, since it sends Ctrl+H as Backspace and Ctrl+M as Enter where it
/// cannot, and the named key's own row says what the key does then.
fn answers() -> impl Iterator<Item = (Key, Chord)> {
    (composer::chords().iter())
        .filter(|(key, _)| !crate::keys::legacy_control_alias(key))
        .map(|(key, what)| (*key, *what))
}

/// The draft's keys for what `chord` does, as a binding reads them.
fn draft(chord: Chord) -> impl Iterator<Item = String> {
    answers()
        .filter(move |(_, what)| *what == chord)
        .map(|(key, _)| crate::keys::name(std::slice::from_ref(&key)))
}

/// The chords of the draft that reach no command, under one branch: the ones
/// that break the line are left to the row that says so. Nothing is listed
/// where the draft answers nothing of its own.
fn draft_keys() -> Vec<Item<Choice>> {
    let mut keys = answers()
        .filter(|(_, what)| *what != Chord::Newline)
        .peekable();

    if keys.peek().is_none() {
        return Vec::new();
    }

    let mut items = vec![item(
        "draft keys",
        "the chords the draft answers itself",
        String::new(),
        Choice::None,
    )];

    items.extend(keys.map(|(key, what)| {
        let name = crate::keys::name(std::slice::from_ref(&key));

        item(&name, about(what), String::new(), Choice::None).at(1)
    }));

    items
}

/// What a chord does, in the words help uses for it.
fn about(chord: Chord) -> &'static str {
    match chord {
        Chord::Start => "the start of the line",
        Chord::End => "the end of the line",
        Chord::Before => "one character back",
        Chord::After => "one character forward",
        Chord::WordBack => "one word back",
        Chord::WordForward => "one word forward",
        Chord::Up => "the row above",
        Chord::Down => "the row below",
        Chord::EraseBefore => "the character before, gone",
        Chord::EraseAfter => "the character after, gone",
        Chord::EraseWordBack => "the word before, gone",
        Chord::EraseWordAfter => "the word after, gone",
        Chord::Kill => "the rest of the line, gone",
        Chord::Yank => "what the kill took, back",
        Chord::Undo => "one step back",
        Chord::Redo => "one step forward",
        Chord::Newline => "the line broken",
    }
}

pub(super) fn listed(title: &str, items: Vec<Item<Choice>>) -> Stage {
    Stage {
        menu: Menu::new(title, items),
        kind: StageKind::List,
    }
}

impl App {
    /// Every command with a name that can act here, and the keys that reach
    /// it from where the person is. One that cannot act is not offered: a row
    /// that could only refuse or do nothing is not a choice.
    pub(super) fn palette(&self) -> Stage {
        let mut facts = lh_view::acts::Facts::of(&self.view.mirror, self.listed_profiles());

        // The one fact only this client keeps: the session it left last.
        facts.previous = Some(self.last_shown().is_some());
        let attached = !self.detach_items().is_empty();
        let named = COMMANDS.iter().filter(|command| {
            let local = match command.action {
                Action::Detach => attached,
                Action::Spell => self.speller.is_some(),
                _ => true,
            };

            !command.name.is_empty() && local && lh_view::acts::acts(command, &facts)
        });

        let items = named.map(|command| {
            let keys = self.keymap.keys(command, Focus::Composer).join(" · ");

            item(command.name, command.about, keys, Choice::Run(command))
        });

        listed("commands", items.collect())
    }

    /// The command palette opened by typing `/` on an empty draft.
    pub(super) fn slash_palette(&self) -> Stage {
        Stage {
            menu: self.palette().menu,
            kind: StageKind::SlashPalette,
        }
    }

    /// Every key, by where it is one, and what the status slot has said of
    /// late. The commands come first: they are what is looked for, and what a
    /// narrow screen must not cut. The notices hang under one branch at the
    /// foot of the list, and the draft's own chords under another at its top,
    /// each closed: they are read when they are asked for.
    pub(super) fn help(&self) -> Stage {
        let places = [
            (Focus::Composer, "in the draft"),
            (Focus::Menu, "in a menu"),
            (Focus::Question, "at a question"),
        ];
        // The branch of notices is given first, where it stands against the
        // query: the keys it hangs under keep the rows above it.
        let mut items = self.said();

        for (focus, place) in places {
            for command in COMMANDS {
                let mut keys = self.keymap.keys(command, focus);

                // The draft breaks the line with chords of its own, which no
                // binding may take: the row that says how says which, and no
                // other names them.
                if focus == Focus::Composer && command.action == Action::Newline {
                    keys.extend(draft(Chord::Newline));
                }

                if !keys.is_empty() {
                    let keys = keys.join(" · ");
                    items.push(item(&keys, command.about, place.into(), Choice::None));
                }
            }
        }

        // The draft's other chords reach no command, so no row of the table
        // above has anywhere to say them: one branch at the top of the list
        // holds them all, closed, and the commands keep the foot.
        items.extend(draft_keys());
        listed("keys", items)
    }

    /// The notices kept, the latest first, under the one row that says what
    /// they are: nothing is listed where nothing was said.
    fn said(&self) -> Vec<Item<Choice>> {
        let kept = self.notices.all();

        if kept.len() == 0 {
            return Vec::new();
        }

        let mut items = vec![item("notices", "", String::new(), Choice::None)];

        items.extend(kept.rev().map(|notice| {
            let said = lh_view::page::lines::calendar::second(
                notice.at_unix_ms,
                self.env.utc_offset_seconds,
            );

            item(&notice.text, "", said, Choice::None).at(1)
        }));

        items
    }

    pub(super) fn stats_menu(&self, report: &lh_client::stats::StatsReport) -> Stage {
        let (about, aside) = (
            self.money_about(&report.summary),
            self.money_aside(&report.summary),
        );

        let s = &report.summary;
        // What the rows are of: the range and the grouping, never how to ask
        // for them, which is help's to say.
        let title = format!("stats · {} · {}", report.scope(), report.group_by.label());

        // Nothing matched is one row, said once, with what there was to
        // match: a table of zeros would read as a session that spent none.
        if s.attempts == 0 {
            return listed(
                &title,
                vec![item(
                    "no attempts match",
                    &format!("{} in all time", fmt_number(report.all_time_attempts)),
                    String::new(),
                    Choice::None,
                )],
            );
        }

        let saved = match s.cache_saved.is_some() || s.estimated_cache_saved.is_some() {
            true => lh_core::usage::dollars(s.cache_saved_usd + s.estimated_cache_saved_usd),
            false => "-".into(),
        };
        let mut items = vec![
            item(
                "attempts",
                &format!(
                    "{} · {} ok · {} failed · {} retried",
                    fmt_count(s.attempts),
                    fmt_count(s.ok_attempts),
                    fmt_count(s.failed_attempts),
                    fmt_count(s.retried_attempts)
                ),
                lh_client::stats::plural(s.requests, "request", "requests"),
                Choice::None,
            ),
            item(
                "tokens",
                &format!(
                    "{} in ({} read) · {} out",
                    fmt_count(s.prompt_tokens),
                    fmt_count(s.cached_tokens),
                    fmt_count(s.completion_tokens)
                ),
                format!("{} total", fmt_count(s.total_tokens)),
                Choice::None,
            ),
            item(
                "write",
                &format!("{} written", fmt_count(s.cache_write_tokens)),
                format!(
                    "1h {} · 5m {}",
                    fmt_count(s.cache_write_1h_tokens),
                    fmt_count(s.cache_write_5m_tokens)
                ),
                Choice::None,
            ),
            item("cost", &about, aside, Choice::None),
            item(
                "cache",
                &format!("{:.0}% hit · {saved} saved", s.cache_hit_pct),
                match s.last_miss_age_ms {
                    Some(age) => format!(
                        "{} (last {} ago)",
                        lh_client::stats::plural(s.cache_misses, "miss", "misses"),
                        fmt_age(age)
                    ),
                    None => lh_client::stats::plural(s.cache_misses, "miss", "misses"),
                },
                Choice::None,
            ),
            item(
                "latency",
                &format!(
                    "ttft p50 {} / p95 {}",
                    fmt_ms(s.ttft_p50_ms),
                    fmt_ms(s.ttft_p95_ms)
                ),
                format!("dec {} t/s", fmt_rate(s.avg_decode_tok_s)),
                Choice::None,
            ),
        ];

        // A plan is not billed per token: what it used is said, and nothing
        // of it is a dollar.
        if s.plan_attempts > 0 {
            items.push(item(
                "plan",
                &format!(
                    "{} · {} tokens",
                    lh_client::stats::plural(s.plan_attempts, "attempt", "attempts"),
                    fmt_count(s.plan_tokens)
                ),
                "not billed per token".into(),
                Choice::None,
            ));
        }
        // An endpoint the file no longer names is read as metered, which is
        // only a guess: the row says how much of the money rests on it.
        if s.unmapped > 0 {
            items.push(item(
                "billing",
                &lh_client::stats::plural(s.unmapped, "attempt", "attempts"),
                "provider not in the file".into(),
                Choice::None,
            ));
        }
        // A purpose and a tool call are counted of every attempt or of no
        // view at all: a view that picks one purpose holds neither.
        if report.purpose.is_none() {
            items.push(item(
                "purpose",
                &format!(
                    "reply {} · summary {} · warm {}",
                    fmt_count(s.reply_attempts),
                    fmt_count(s.summary_attempts),
                    fmt_count(s.warm_attempts)
                ),
                lh_client::stats::plural(s.logs, "log", "logs"),
                Choice::None,
            ));
            items.push(item(
                "tools",
                &lh_client::stats::plural(s.tool_calls, "call", "calls"),
                format!("{} failed", fmt_count(s.tool_failures)),
                Choice::None,
            ));
        }
        // One bucket is the summary said again: only a split of two or more
        // says something the rows above do not.
        let buckets = match report.buckets.len() > 1 {
            true => report.buckets.as_slice(),
            false => &[],
        };
        for b in buckets {
            let detail = format!(
                "{} reqs · {} tok ({:.1}%) · cache {:.1}% · ttft {} · dec {}",
                fmt_count(b.requests),
                fmt_count(b.total_tokens),
                b.token_share_pct,
                b.cache_hit_pct,
                fmt_ms(b.ttft_p50_ms),
                fmt_rate(b.avg_decode_tok_s),
            );
            let cost = format!("{} ({:.1}%)", self.money_about(b), b.cost_share_pct);
            items.push(item(&b.key, &detail, cost, Choice::None));
        }
        listed(&title, items)
    }

    /// What the money of a report is, in its row's own words: every priced
    /// response summed, or `plan` where nothing bills by the token.
    fn money_about(&self, s: &lh_client::stats::StatsBucket) -> String {
        if s.cost.is_some() || s.estimated_cost.is_some() {
            return lh_core::usage::dollars(s.cost_usd + s.estimated_usd);
        }
        match s.plan_attempts > 0 {
            true => "plan".into(),
            false => "-".into(),
        }
    }

    /// How much of the row the money is: what the provider priced, what a
    /// local rate had to stand in for, and what nobody priced at all.
    fn money_aside(&self, s: &lh_client::stats::StatsBucket) -> String {
        let mut parts = Vec::new();
        let priced = s.reported + s.included;

        if priced > 0 {
            parts.push(format!("{} priced", fmt_count(priced)));
        }
        if s.estimated > 0 {
            parts.push(format!("{} local", fmt_count(s.estimated)));
        }
        if s.unknown > 0 {
            parts.push(format!("{} unknown", fmt_count(s.unknown)));
        }
        parts.join(" · ")
    }

    /// The stage that asks for what `command` needs, if it needs anything.
    pub(super) fn argument(&self, command: &Command) -> Option<Stage> {
        let stage = |menu| Stage {
            menu,
            kind: StageKind::Text(command.action),
        };
        let typed = |title: &str, text: &str| stage(Menu::new(title, Vec::new()).typed(text));
        let default_title = || format!("{} · {}", command.name, command.about);
        let glance = &self.view.mirror.glance;

        Some(match (command.argument, command.action) {
            (Argument::None, _) => return None,

            (Argument::Text, Action::Name) => typed("name", glance.name.as_deref().unwrap_or("")),
            (Argument::Text, Action::Stats) => typed("stats", ""),
            (Argument::Text, Action::Explain) => {
                let (session, call) = self.waiting_target()?;
                let title = match lh_client::approvals::relative_child(&self.view.session, session)
                {
                    Some(child) => format!("deny {child} · what to do instead"),
                    None => "deny · what to do instead".into(),
                };

                Stage {
                    menu: Menu::new(&title, Vec::new()).multiline(),
                    kind: StageKind::Explain {
                        session: session.to_owned(),
                        call: call.to_owned(),
                    },
                }
            }
            // The models read down, the profile's own first, as the
            // configuration writes them.
            (Argument::Text, Action::Model) => Stage {
                menu: Menu::new(&default_title(), Vec::new())
                    .typed("")
                    .reads(Reading::Down),
                kind: StageKind::Text(Action::Model),
            },

            // The words typed say where the shell runs: the session's
            // shells are listed, each with where it runs now, in the words
            // the banner says it, and any staged move waiting for the next
            // request.
            (Argument::Text, Action::Shell) => {
                let effective = lh_view::effective_shells(&self.view.mirror);
                let shell = |shell: &Shell| {
                    let choice = Choice::Shell(shell.name.clone());
                    let about = lh_view::shell_about(shell, glance.home.as_deref());
                    let committed = glance.shells.iter().find(|s| s.name == shell.name);
                    let moved = committed != Some(shell);

                    match moved {
                        true => item(&shell.name, &about, "next".into(), choice),
                        false => item(&shell.name, &about, String::new(), choice),
                    }
                };
                let items = effective.iter().map(shell).collect();
                let asks = "shell · a shell, then where it runs, such as a directory";

                stage(Menu::new(asks, items))
            }
            (Argument::Text, _) => typed(&default_title(), ""),

            (Argument::Effort, _) => {
                let efforts = self.here().efforts();
                let items: Vec<_> = (efforts.iter())
                    .map(|&(effort, standing)| {
                        let aside = standing.word().into();

                        item(effort.label(), "", aside, Choice::Effort(effort))
                    })
                    .collect();

                // The menu opens on what the session has now, wherever the
                // offer stands it.
                let mut stage = listed("effort", items);
                let now = |(_, standing): &(Effort, Standing)| *standing == Standing::Now;
                if let Some(place) = efforts.iter().position(now) {
                    stage.menu.opens_on(place);
                }

                stage
            }

            // The sub-agent settings come first, then what the grant holds
            // of the tool, each as it is now.
            (Argument::Held, Action::Switch(Builtin::Agent)) => self.agent_stage(),

            // What the grant holds of the tool, each as it is now. With
            // nothing held there is nothing to ask.
            (Argument::Held, Action::Switch(tool)) => {
                let asks = format!("{} · off for this conversation, or on again", tool.name());

                Stage {
                    menu: Menu::new(&asks, self.held(tool)?),
                    kind: StageKind::Held(tool),
                }
            }
            (Argument::Held, _) => return None,
        })
    }

    /// Where the conversation can stand, as the tree its records make. It
    /// reads as the chat does, oldest first, and opens on where the
    /// conversation stands, every branch it left open to sight.
    pub(super) fn timeline(&self) -> Option<Stage> {
        let (items, open, now) = self.points();
        if items.is_empty() {
            return None;
        }

        let mut menu = Menu::new("timeline", items).reads(Reading::Down);
        menu.opening(&open);
        menu.opens_on(now);

        Some(Stage {
            menu,
            kind: StageKind::Timeline,
        })
    }

    /// Lists the timeline anew once more of the log is read. Whether one is
    /// open.
    pub(super) fn relist_timeline(&mut self) -> bool {
        let timeline = |stage: &Stage| matches!(stage.kind, StageKind::Timeline);
        let Some(at) = self.menus.iter().position(timeline) else {
            return false;
        };
        let (items, open, now) = self.points();
        let menu = &mut self.menus[at].menu;
        // The cursor is on no point only while the one it is to open on is
        // still to be read.
        let unplaced = matches!(menu.chosen(), Some(Choice::None));

        menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Point { to: a }, Choice::Point { to: b }) if a == b),
        );
        menu.opening(&open);
        if unplaced {
            menu.opens_on(now);
        }
        true
    }

    /// The rows of the timeline, those to be open, and the one the
    /// conversation stands at. A row over them says there is more of the log
    /// than was read.
    fn points(&self) -> (Vec<Item<Choice>>, Vec<usize>, usize) {
        let history = self.view.mirror.history();
        let timeline = history.timeline();
        let now = timeline.now();
        let above = usize::from(history.first() > 0);

        let mut items = Vec::new();
        let mut open = BTreeSet::new();
        // The rows on the way to `at` are open.
        let mut show = |at: usize| {
            let mut under = timeline.parent(at);

            while let Some(at) = under {
                open.insert(at + above);
                under = timeline.parent(at);
            }
        };

        if above > 0 {
            let about = "before what was read of the log";
            items.push(item("earlier…", about, String::new(), Choice::None));
        }
        for (at, point) in timeline.points().iter().enumerate() {
            let (name, about, aside) = lh_view::point_words(point, now == Some(at));

            items.push(item(&name, &about, aside, Choice::Point { to: point.to }).at(point.depth));
            // The calls of a turn stay closed under its prompt.
            if !matches!(point.what, What::Call { .. }) || now == Some(at) {
                show(at);
            }
        }

        (
            items,
            open.into_iter().collect(),
            now.map_or(0, |now| now + above),
        )
    }

    /// Stands the conversation where a point of the timeline is. Nothing is
    /// lost by it, so nothing is asked.
    fn back_to(&mut self, to: Seq, intents: &mut Vec<Intent>) {
        self.menus.clear();

        match self.here().rewind(self.tag + 1, to) {
            Ok(Back {
                up: Some(up),
                draft,
            }) => {
                self.tag += 1;
                intents.push(Intent::Send(up));
                self.view.rewinding = Some((self.tag, draft));
            }
            Ok(Back { up: None, draft }) => {
                let written = &self.written;
                let told = (self.view).went_back(draft, &|text| recall::recalls(written, text));

                if let Some(told) = told {
                    self.tell(told);
                }
            }
            Err(said) => self.say_so(said),
        }
    }

    /// What the grant holds of `tool`, each as it is now (or staged for the
    /// next request) and with the switch that turns its effective state the
    /// other way. Nothing held is nothing to list.
    fn held(&self, tool: Builtin) -> Option<Vec<Item<Choice>>> {
        let held = self.here().held(tool);
        let items = held.into_iter().map(|(name, on, said)| {
            let switch = Switch {
                tool,
                name: name.clone(),
                on: !on,
            };

            item(&name, "", said.into(), Choice::Switch(switch))
        });
        let items: Vec<_> = items.collect();

        (!items.is_empty()).then_some(items)
    }

    /// The sub-agent settings rows: model, effort and running cap, each
    /// with what it is now, then the profiles the grant holds.
    fn agent_items(&self) -> Vec<Item<Choice>> {
        let settings = self.here().agent_settings();
        let mut items: Vec<_> = (settings.into_iter())
            .map(|(setting, now)| {
                let choice = Choice::AgentSetting(setting);

                item(setting.name(), setting.about(), now, choice)
            })
            .collect();
        if let Some(mut held) = self.held(Builtin::Agent) {
            items.append(&mut held);
        }
        items
    }

    fn agent_stage(&self) -> Stage {
        Stage {
            menu: Menu::new(
                "agent · model, effort, max, or a profile off for this conversation",
                self.agent_items(),
            ),
            kind: StageKind::Agent,
        }
    }

    fn open_agent_models(&mut self, intents: &mut Vec<Intent>) {
        self.tag += 1;
        intents.push(Intent::Send(Up::Models { tag: self.tag }));
        let stage = Stage {
            menu: Menu::new("agent model", Vec::new())
                .typed("")
                .reads(Reading::Down),
            kind: StageKind::AgentModel,
        };
        self.menus.clear();
        self.menus.push(stage);
    }

    fn open_agent_effort(&mut self) {
        let efforts = self.here().agent_efforts();
        let items = (efforts.into_iter())
            .map(|(effort, standing)| {
                let name = effort.map_or(OWN, |effort| effort.label());

                item(
                    name,
                    "",
                    standing.word().into(),
                    Choice::AgentEffort(effort),
                )
            })
            .collect();
        let mut stage = listed("agent effort", items);
        stage.kind = StageKind::AgentEffort;
        self.menus.clear();
        self.menus.push(stage);
    }

    fn open_agent_max(&mut self) {
        let title = format!("agent max · 1 to {AGENT_MAX_LIMIT}, empty for the profile's own");
        let stage = Stage {
            menu: Menu::new(&title, Vec::new()).typed(""),
            kind: StageKind::AgentMax,
        };
        self.menus.clear();
        self.menus.push(stage);
    }

    /// The session said something: an open list of what it holds says how
    /// each is now. The cursor stays on the one it was on.
    pub(super) fn reheld(&mut self) {
        let which = self.menus.last().and_then(|stage| match stage.kind {
            StageKind::Held(tool) => Some((Some(tool), false)),
            StageKind::Agent => Some((None, true)),
            _ => None,
        });
        let items = match which {
            Some((Some(tool), _)) => self.held(tool),
            Some((None, true)) => Some(self.agent_items()),
            _ => None,
        };

        let (Some(stage), Some(items)) = (self.menus.last_mut(), items) else {
            return;
        };

        stage.menu.relist(items, |a, b| match (a, b) {
            (Choice::Switch(a), Choice::Switch(b)) => a.name == b.name,
            (Choice::AgentSetting(a), Choice::AgentSetting(b)) => {
                std::mem::discriminant(a) == std::mem::discriminant(b)
            }
            _ => false,
        });
    }

    /// A key no binding took, in the menu: it is typed.
    pub(super) fn typed(&mut self, key: Key, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last_mut() else {
            return;
        };
        let bound = key.for_binding();

        // A leading `/` on an empty draft opened the palette: pressing `/` or
        // Space before typing a command name lets paths like `/Users/...` or
        // literal `/ ` be typed naturally.
        if matches!(stage.kind, StageKind::SlashPalette) && stage.menu.query().is_empty() {
            let literal = if bound == Key::new(Code::Char('/')) {
                Some("/")
            } else if bound == Key::new(Code::Char(' ')) {
                Some("/ ")
            } else {
                None
            };

            if let Some(literal) = literal {
                self.menus.clear();
                self.write(literal);
                return;
            }
        }

        // A command's name and a space, as one types a command: what
        // follows is its argument.
        let named = matches!(
            stage.menu.chosen(),
            Some(Choice::Run(command))
                if command.argument != Argument::None && command.name == stage.menu.query()
        );
        if named && bound == Key::new(Code::Char(' ')) {
            return self.choose(intents);
        }

        stage.menu.key(key);

        // In an `@` mention, Space ends the token and inserts literal text
        // into the draft; zero-match letters stay open so Backspace can fix
        // typos in place.
        if matches!(stage.kind, StageKind::Load) && bound == Key::new(Code::Char(' ')) {
            let typed = format!("{}{}", along::SIGIL, stage.menu.query());

            self.menus.clear();
            self.write(&typed);
        }
    }

    /// Tab: on to the argument of a command that takes one, and otherwise
    /// the name of what the cursor is on.
    pub(super) fn complete(&mut self, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last_mut() else {
            return;
        };

        match stage.menu.chosen() {
            Some(Choice::Run(command)) if command.argument != Argument::None => {
                self.choose(intents);
            }
            _ => stage.menu.complete(),
        }
    }

    /// Activates the selected item; disclosure is handled before choosing.
    pub(super) fn choose(&mut self, intents: &mut Vec<Intent>) {
        let Some(stage) = self.menus.last() else {
            return;
        };

        // Where text is asked for, what is listed and chosen goes first:
        // the text is the choice only when it names nothing listed.
        let chosen = stage.menu.chosen().cloned();

        // A mention that names no file listed is the text it was: `@` and
        // what was typed after it go into the draft.
        if matches!(stage.kind, StageKind::Load) && chosen.is_none() {
            let typed = format!("{}{}", along::SIGIL, stage.menu.query());

            self.menus.clear();
            return self.write(&typed);
        }

        // A shell runs where any text says, a word of what is listed too: a
        // shell is chosen from the list only while nothing is typed.
        let typed = !stage.menu.query().trim().is_empty();
        let chosen =
            chosen.filter(|_| !(typed && matches!(stage.kind, StageKind::Text(Action::Shell))));

        if let StageKind::Explain { session, call } = &stage.kind
            && chosen.is_none()
        {
            let (session, call) = (session.clone(), call.clone());
            let text = stage.menu.query().trim().to_owned();
            let note = (!text.is_empty()).then_some(text);

            self.menus.clear();
            self.answer_target(session, call, Approval::Deny, note, intents);
            return;
        }

        if matches!(stage.kind, StageKind::AgentMax) {
            let text = stage.menu.query().trim().to_owned();

            self.menus.clear();
            self.say_agent_max(&text, intents);
            return;
        }

        let text_action = match stage.kind {
            StageKind::Text(action) => Some(action),
            StageKind::Load
            | StageKind::Explain { .. }
            | StageKind::List
            | StageKind::Timeline
            | StageKind::SlashPalette
            | StageKind::Sessions
            | StageKind::Search { .. }
            | StageKind::Held(_)
            | StageKind::Agent
            | StageKind::AgentModel
            | StageKind::AgentEffort
            | StageKind::AgentMax
            | StageKind::Detach => None,
        };
        if let (Some(action), None) = (text_action, &chosen) {
            let text = stage.menu.query().trim().to_owned();

            self.menus.clear();
            return self.say(action, text, intents);
        }

        match chosen {
            Some(Choice::Run(command)) => {
                let open = self.menus.len();

                self.invoke(command, intents);

                if self.menus.len() <= open {
                    self.menus.clear();
                }
            }

            // The effort the session will run at is no change: the one
            // staged for its next request where one waits, else the one in
            // force. The menu closes, and nothing goes to the owner. Choosing
            // the one in force over a staged change sends it, and takes the
            // change back.
            Some(Choice::Effort(effort))
                if effort == lh_view::settings::effort_next(&self.view.mirror) =>
            {
                self.menus.clear();
            }

            Some(Choice::Effort(effort)) => {
                self.menus.clear();

                let change = Change {
                    effort: Some(effort),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Some(Choice::Session(session)) => {
                self.show(&session);
                self.menus.clear();
            }

            Some(Choice::Line { key, line }) => {
                // The line chosen, not a word of what was typed: the block
                // may show more than one of them, and this is the one the
                // person read and went to.
                let chosen = self.source_line(key, line);

                self.sought = stage.menu.query().to_owned();
                self.menus.clear();
                self.reveal(key, chosen.as_deref());
            }

            Some(Choice::Profile(profile)) => {
                self.menus.clear();
                self.say(Action::Profile, profile, intents);
            }

            Some(Choice::Model(model)) => {
                let agent = matches!(
                    self.menus.last().map(|stage| &stage.kind),
                    Some(StageKind::AgentModel)
                );

                self.menus.clear();
                if agent {
                    let change = Change {
                        agent_model: Some(model),
                        ..Change::default()
                    };
                    self.set(change, intents);
                } else {
                    self.say(Action::Model, model, intents);
                }
            }

            Some(Choice::AgentSetting(setting)) => {
                self.menus.clear();
                match setting {
                    AgentSetting::Model => self.open_agent_models(intents),
                    AgentSetting::Effort => self.open_agent_effort(),
                    AgentSetting::Max => self.open_agent_max(),
                }
            }

            Some(Choice::AgentEffort(effort)) => {
                self.menus.clear();
                let change = Change {
                    agent_effort: Some(effort),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Some(Choice::Shell(shell)) => {
                self.menus.clear();
                self.say(Action::Shell, shell, intents);
            }

            // The list stays for the next one, with all of it to see: what
            // was typed found this one. The session's word of the change
            // is what turns the row.
            Some(Choice::Switch(switch)) => {
                if let Some(stage) = self.menus.last_mut() {
                    stage.menu.clear();
                }

                let change = Change {
                    switch: Some(switch),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Some(Choice::Text(text)) => {
                self.menus.clear();
                self.write(&text);
            }

            Some(Choice::Correct { wrong, with }) => {
                self.menus.clear();
                self.correct(&wrong, &with);
            }

            Some(Choice::Learn(word)) => {
                self.menus.clear();
                self.learn(word, intents);
            }

            Some(Choice::File(name)) => {
                // A name is a word of its own.
                let begins = self.view.composer.begins_word();
                let gap = if begins { "" } else { " " };

                self.menus.clear();
                self.write(&format!("{gap}{}{name} ", along::SIGIL));
            }

            Some(Choice::Attached(name)) => {
                let begins = self.view.composer.begins_word();
                let gap = if begins { "" } else { " " };

                self.menus.clear();
                self.write(&format!("{gap}{name} "));
            }

            Some(Choice::DetachSlot(slot)) => {
                self.detach_slot(slot);
            }

            Some(Choice::DetachAll) => {
                self.detach_all();
            }

            Some(Choice::Point { to }) => self.back_to(to, intents),

            Some(Choice::Archive { session, listed }) => {
                if listed {
                    self.menus.pop();
                } else {
                    self.menus.clear();
                }

                // A draft the person gives up with the session is kept with
                // the prompts written before, as one nobody sent.
                self.unsent(&session, intents);

                self.tag += 1;
                intents.push(Intent::Send(Up::Archive {
                    tag: self.tag,
                    session,
                }));
            }

            Some(Choice::Delete { session, listed }) => {
                // The name it had when it was asked for, while it is still
                // known: only this request's own `Done` speaks of its files.
                let label = self.label(&session);

                // Its files go, and the draft among them: what was typed is
                // kept with the prompts written before.
                self.unsent(&session, intents);

                if listed {
                    self.menus.pop();
                } else {
                    self.menus.clear();
                }

                self.tag += 1;
                self.deleting = Some((self.tag, label));
                intents.push(Intent::Send(Up::Delete {
                    tag: self.tag,
                    session,
                }));
            }

            // The query leaves nothing to choose, or the row only informs.
            Some(Choice::None) | None => {}
        }
    }

    /// The owner's profiles have come: the stage that asks for one lists
    /// them, under what was typed meanwhile.
    pub(super) fn offer(&mut self, profiles: Vec<String>) {
        let asks = |stage: &&mut Stage| matches!(stage.kind, StageKind::Text(Action::Profile));
        let Some(stage) = self.menus.iter_mut().find(asks) else {
            return;
        };

        // The one the session has, and any staged change waiting for the next
        // request, are said.
        let now = self.view.mirror.glance.profile.as_str();
        let pending = self.view.mirror.runtime.pending.profile.as_deref();
        let pending = pending.filter(|&next| next != now);
        let place = (!now.is_empty())
            .then(|| profiles.iter().position(|name| name == now))
            .flatten();
        let items = profiles
            .into_iter()
            .map(|name| {
                let aside = if name == now {
                    "now"
                } else if pending == Some(name.as_str()) {
                    "next"
                } else {
                    ""
                };

                item(&name, "", aside.into(), Choice::Profile(name.clone()))
            })
            .collect();

        // The list opens on the profile the session has now.
        if let Some(place) = place {
            stage.menu.opens_on(place);
        }
        stage.menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Profile(a), Choice::Profile(b)) if a == b),
        );
    }

    /// The owner's models have come: the stage that asks for one lists the
    /// profile's own first, then each name the configuration writes, under
    /// what was typed meanwhile. The view does not know which model the
    /// session runs on, so the list opens on the first item.
    pub(super) fn offer_models(&mut self, models: Vec<String>) {
        let asks = |stage: &&mut Stage| {
            matches!(
                stage.kind,
                StageKind::Text(Action::Model) | StageKind::AgentModel
            )
        };
        let Some(stage) = self.menus.iter_mut().find(asks) else {
            return;
        };

        let own = item(
            "profile's own",
            "",
            String::new(),
            Choice::Model(String::new()),
        );
        let items = std::iter::once(own)
            .chain(models.into_iter().map(|name| {
                let value = Choice::Model(name.clone());
                item(&name, "", String::new(), value)
            }))
            .collect();

        stage.menu.relist(
            items,
            |a, b| matches!((a, b), (Choice::Model(a), Choice::Model(b)) if a == b),
        );
    }

    /// What was typed for `action`.
    fn say(&mut self, action: Action, text: String, intents: &mut Vec<Intent>) {
        let text = Some(text).filter(|text| !text.is_empty());

        match action {
            // No name is the name taken away.
            Action::Name => {
                let change = Change {
                    name: Some(text.unwrap_or_default()),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            // No profile is the owner's default.
            Action::Profile => {
                let change = Change {
                    profile: Some(text.unwrap_or_default()),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            // No model is the profile's own.
            Action::Model => {
                let change = Change {
                    model: Some(text.unwrap_or_default()),
                    ..Change::default()
                };
                self.set(change, intents);
            }

            Action::Shell => self.launch(&text.unwrap_or_default(), intents),

            Action::Attach => self.attach_path(text.unwrap_or_default(), intents),

            Action::Stats => intents.push(Intent::Stats(text.unwrap_or_default())),

            _ => {}
        }
    }

    fn say_agent_max(&mut self, text: &str, intents: &mut Vec<Intent>) {
        let max = match lh_view::ask::agent_max(text) {
            Ok(max) => max,
            Err(said) => return self.say_so(said),
        };
        let change = Change {
            agent_max: Some(max),
            ..Change::default()
        };
        self.set(change, intents);
    }

    /// Sends what `up` makes under the next tag, and says which it was.
    pub(super) fn tagged(
        &mut self,
        up: impl FnOnce(String, u64) -> Up,
        intents: &mut Vec<Intent>,
    ) -> u64 {
        self.tag += 1;
        intents.push(Intent::Send(up(self.view.session.clone(), self.tag)));

        self.tag
    }

    /// Asks for a shell of the session to run where the rest of `text` says:
    /// the shell `text` begins with the name of, else the first. With nothing
    /// to read, the shell's own record is run again where it runs now.
    fn launch(&mut self, text: &str, intents: &mut Vec<Intent>) {
        let shells = lh_view::effective_shells(&self.view.mirror);
        let names = (shells.iter()).map(|shell| shell.name.as_str());
        let Some(launch) = lh_view::settings::launch(names, text) else {
            return self.tell(lh_view::settings::NO_SHELL.into());
        };
        let change = Change {
            shell: Some(launch),
            ..Change::default()
        };
        self.set(change, intents);
    }

    /// Asks for the session's settings to change.
    pub(super) fn set(&mut self, change: Change, intents: &mut Vec<Intent>) {
        // What a part of the border already says needs no notice: the notice
        // is for a change nothing on the screen shows.
        let unshown = self.change_unshown(&change);
        let asked = self.here().set(self.tag + 1, change.clone());
        let asked = asked.map(|(up, said)| (up, said.filter(|_| unshown)));

        if self.ask_of(asked, intents) {
            let session = self.view.session.clone();

            self.origin.picks.ask(self.tag, &session, &change);
        }
    }

    /// Whether no part of the border carries `change`: a profile and an
    /// effort it says have a part, and a shell and a switch have none.
    fn change_unshown(&self, change: &Change) -> bool {
        // The border has no part for the model, so it never says one.
        if change.model.is_some()
            || change.agent_model.is_some()
            || change.agent_effort.is_some()
            || change.agent_max.is_some()
        {
            return true;
        }
        if change.profile.is_some() {
            return !self.shows_profile();
        }
        if change.effort.is_some() {
            return !self.shows_effort();
        }

        change.shell.is_some() || change.switch.is_some()
    }
}

/// The one stage between a choice that loses something and taking it.
pub(super) fn confirm(
    title: &str,
    name: &str,
    about: &str,
    aside: String,
    choice: Choice,
) -> Stage {
    listed(title, vec![item(name, about, aside, choice)])
}

/// Find a history node by its stable identity.
pub(super) fn find(nodes: &[Node], id: Id) -> Option<&Node> {
    nodes.iter().find_map(|node| match node.id == id {
        true => Some(node),
        false => find(&node.children, id),
    })
}
