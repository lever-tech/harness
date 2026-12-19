//! What the app lists in the menu, and what it does with the choice.
//!
//! A chosen command that needs something opens the next stage on top of the
//! one it was chosen in, so going back is one stage at a time. One that
//! needs nothing more runs, and the menu is gone.
use super::{App, Intent, along};
use crate::{
    command::{Action, Argument, COMMANDS, Command, Focus},
    composer::{self, Chord},
    menu::{Item, Menu, Reading},
    page,
    settings::Change,
};
use lh_core::tool::Builtin;
use lh_core::{
    argv::Shell,
    model::Effort,
    policy::Approval,
    record::{AGENT_MAX_LIMIT, Switch},
};
use lh_front::keys::{Code, Key};
use lh_session::stats::{fmt_age, fmt_count, fmt_ms, fmt_number, fmt_rate};
use lh_session::{
    history::{Id, Node, Point},
    protocol::Up,
    record::Seq,
};

pub(super) struct Stage {
    pub(super) menu: Menu<Choice>,
    pub(super) kind: StageKind,
}

pub(super) enum StageKind {
    List,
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

#[derive(Clone, Copy)]
pub(super) enum AgentSetting {
    Model,
    Effort,
    Max,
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
    /// Stand the conversation at a point of the timeline, by its place in
    /// it: the prompt that was written there comes back to be sent again,
    /// where one stood there.
    Point {
        at: usize,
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
        let mut facts = crate::acts::Facts::of(&self.view.mirror, self.listed_profiles());

        // The one fact only this client keeps: the session it left last.
        facts.previous = Some(self.last_shown().is_some());
        let attached = !self.detach_items().is_empty();
        let named = COMMANDS.iter().filter(|command| {
            let local = command.action != Action::Detach || attached;

            !command.name.is_empty() && local && crate::acts::acts(command, &facts)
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
            let said = crate::page::lines::calendar::second(
                notice.at_unix_ms,
                self.env.utc_offset_seconds,
            );

            item(&notice.text, "", said, Choice::None).at(1)
        }));

        items
    }

    pub(super) fn stats_menu(&self, report: &lh_session::stats::StatsReport) -> Stage {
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
                lh_session::stats::plural(s.requests, "request", "requests"),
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
                        lh_session::stats::plural(s.cache_misses, "miss", "misses"),
                        fmt_age(age)
                    ),
                    None => lh_session::stats::plural(s.cache_misses, "miss", "misses"),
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
                    lh_session::stats::plural(s.plan_attempts, "attempt", "attempts"),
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
                &lh_session::stats::plural(s.unmapped, "attempt", "attempts"),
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
                lh_session::stats::plural(s.logs, "log", "logs"),
                Choice::None,
            ));
            items.push(item(
                "tools",
                &lh_session::stats::plural(s.tool_calls, "call", "calls"),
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
    fn money_about(&self, s: &lh_session::stats::StatsBucket) -> String {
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
    fn money_aside(&self, s: &lh_session::stats::StatsBucket) -> String {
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
                let title = match lh_session::approvals::relative_child(&self.view.session, session)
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
            (Argument::Text, Action::Compact) => {
                stage(Menu::new(&default_title(), Vec::new()).multiline())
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
                let effective = crate::effective_shells(&self.view.mirror);
                let shell = |shell: &Shell| {
                    let choice = Choice::Shell(shell.name.clone());
                    let about = crate::shell_about(shell, glance.home.as_deref());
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
                let now = glance.effort.unwrap_or(Effort::Default);
                let pending = self
                    .view
                    .mirror
                    .runtime
                    .pending
                    .effort
                    .map(|effort| effort.unwrap_or(Effort::Default));
                let offered = self
                    .view
                    .mirror
                    .runtime
                    .efforts
                    .as_deref()
                    .unwrap_or(&Effort::ALL);
                let pending = pending.filter(|&next| next != now);
                let items: Vec<_> = offered
                    .iter()
                    .copied()
                    .map(|effort| {
                        let aside = if effort == now {
                            "now"
                        } else if pending == Some(effort) {
                            "next"
                        } else {
                            ""
                        };

                        item(effort.label(), "", aside.into(), Choice::Effort(effort))
                    })
                    .collect();

                // The menu opens on what the session has now, wherever the
                // offer stands it.
                let mut stage = listed("effort", items);
                if let Some(place) = offered.iter().position(|effort| *effort == now) {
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

    /// The points of the conversation a person can stand at again, as the
    /// tree they make: a prompt under the state it was sent from, the calls of
    /// a reply under the prompt that made it, and where a branch ended under
    /// the last of them. It reads as the chat does,
    /// oldest first, with the way to the point the conversation is in open;
    /// the cursor is on that point, and a state before what the window holds
    /// is a row of its own. A state that is no point's opens on the point
    /// before it, and on nothing where it stands before the window's own.
    pub(super) fn timeline(&self) -> Option<Stage> {
        let timeline = self.view.mirror.history().timeline();
        let points = timeline.points();
        let current = timeline.current();

        if points.is_empty() && !timeline.earlier() {
            return None;
        }

        let mut items: Vec<Item<Choice>> = (points.iter().enumerate())
            .map(|(index, point)| {
                let (name, about, aside) = crate::point_words(point, current == Some(index));

                item(&name, &about, aside, Choice::Point { at: index }).at(point.depth)
            })
            .collect();

        // The conversation is before the first record the window holds: no
        // point of it says where it is, and the row that does stands where
        // the history begins.
        let earlier = timeline.earlier();
        if earlier {
            let before = "before the history this window holds";
            items.insert(0, item("earlier…", before, "now".to_owned(), Choice::None));
        }

        let mut stage = Stage {
            menu: Menu::new("timeline", items).reads(Reading::Down),
            kind: StageKind::List,
        };

        // Where the conversation is no point's state, the row it opens on is
        // the end of the way to it: the point before it.
        if let Some(at) = current.or(timeline.tip()) {
            stage.menu.opening(&way_to(points, at));
            stage.menu.opens_on(at);
        }
        if earlier {
            stage.menu.opens_on(0);
        }
        Some(stage)
    }

    /// Stands the conversation where a point of the timeline is. Nothing is
    /// lost by it, so nothing is asked: a turn at work refuses it, and the
    /// point the conversation is on changes nothing, whether it is in that
    /// state or on the way past it.
    fn back_to(&mut self, at: usize, intents: &mut Vec<Intent>) {
        self.menus.clear();

        let timeline = self.view.mirror.history().timeline();
        let Some(point) = timeline.points().get(at) else {
            return;
        };
        let to = point.to;
        let draft = point.prompt().map(str::to_owned);
        // The row the conversation is on is the row it opens on, and going
        // there is going nowhere: where the state is no point's, the point
        // before it is that row.
        let on = timeline.here(at) || timeline.tip() == Some(at);

        if on {
            return self.tell("already here".into());
        }
        if self.view.mirror.status.is_some() {
            return self.tell("a turn runs: go back when it ends".into());
        }

        let tag = self.tagged(|session, tag| Up::Rewind { tag, session, to }, intents);
        self.view.rewinding = draft.map(|draft| (tag, draft));
    }

    /// What the grant holds of `tool`, each as it is now (or staged for the
    /// next request) and with the switch that turns its effective state the
    /// other way. Nothing held is nothing to list.
    fn held(&self, tool: Builtin) -> Option<Vec<Item<Choice>>> {
        let held = self
            .view
            .mirror
            .glance
            .held
            .get(tool.name())
            .filter(|held| !held.is_empty())?;

        let items = held.iter().map(|name| {
            let (effective_on, aside) = crate::switch_state(&self.view.mirror, tool, name);
            let switch = Switch {
                tool,
                name: name.clone(),
                on: !effective_on,
            };

            item(name, "", aside.into(), Choice::Switch(switch))
        });

        Some(items.collect())
    }

    /// The sub-agent settings rows: model, effort and running cap, each
    /// with what it is now, then the profiles the grant holds.
    fn agent_items(&self) -> Vec<Item<Choice>> {
        let runtime = &self.view.mirror.runtime;
        let model = runtime
            .agent_model
            .clone()
            .unwrap_or_else(|| "profile's own".into());
        let effort = runtime
            .agent_effort
            .map(|effort| effort.label().to_owned())
            .unwrap_or_else(|| "profile's own".into());
        let max = runtime
            .agent_max
            .unwrap_or_else(|| runtime.agent_max_default.unwrap_or(32))
            .to_string();
        let mut items = vec![
            item(
                "model",
                "what sub-agents run on",
                model,
                Choice::AgentSetting(AgentSetting::Model),
            ),
            item(
                "effort",
                "what effort sub-agents run at",
                effort,
                Choice::AgentSetting(AgentSetting::Effort),
            ),
            item(
                "max",
                "how many sub-agents may run at once",
                max,
                Choice::AgentSetting(AgentSetting::Max),
            ),
        ];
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
        let runtime = &self.view.mirror.runtime;
        let now = runtime.agent_effort;
        let pending = runtime
            .pending
            .agent_effort
            .filter(|pending| *pending != now);
        let aside = |choice: Option<Effort>| {
            if choice == now {
                "now"
            } else if pending == Some(choice) {
                "next"
            } else {
                ""
            }
        };
        let own = item(
            "profile's own",
            "",
            aside(None).into(),
            Choice::AgentEffort(None),
        );
        let items = std::iter::once(own)
            .chain(Effort::ALL.into_iter().map(|effort| {
                item(
                    effort.label(),
                    "",
                    aside(Some(effort)).into(),
                    Choice::AgentEffort(Some(effort)),
                )
            }))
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
                if effort == crate::settings::effort_next(&self.view.mirror) =>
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
                let action = match stage.kind {
                    StageKind::Text(action) => action,
                    _ => Action::New,
                };

                self.menus.clear();
                self.say(action, profile, intents);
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

            Some(Choice::Point { at }) => self.back_to(at, intents),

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
        let asks = |stage: &&mut Stage| {
            matches!(stage.kind, StageKind::Text(Action::New | Action::Profile))
        };
        let Some(stage) = self.menus.iter_mut().find(asks) else {
            return;
        };

        // Where the session's own profile is asked for, the one it has and any
        // staged change waiting for the next request are said.
        let (now, pending) = match stage.kind {
            StageKind::Text(Action::Profile) => (
                self.view.mirror.glance.profile.as_str(),
                self.view.mirror.runtime.pending.profile.as_deref(),
            ),
            _ => ("", None),
        };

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
            Action::Compact => {
                if self.lost.is_none()
                    && self.view.mirror.runtime.can_compact
                    && self.view.mirror.runtime.defers_settings
                {
                    self.tell("compacts on the next request".into());
                }

                let compact = |session, tag| Up::Compact {
                    tag,
                    session,
                    focus: text,
                };
                self.tagged(compact, intents);
            }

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

            // No profile is the owner's default.
            Action::New => self.create(text.unwrap_or_default(), intents),

            Action::Attach => self.attach_path(text.unwrap_or_default(), intents),

            Action::Stats => intents.push(Intent::Stats(text.unwrap_or_default())),

            _ => {}
        }
    }

    fn say_agent_max(&mut self, text: &str, intents: &mut Vec<Intent>) {
        let trimmed = text.trim();
        let max = if trimmed.is_empty() {
            None
        } else {
            match trimmed.parse::<u32>() {
                Ok(max) if (1..=AGENT_MAX_LIMIT).contains(&max) => Some(max),
                _ => {
                    self.tell(format!(
                        "not set: max must be 1 to {AGENT_MAX_LIMIT}, or empty for the profile's own"
                    ));
                    return;
                }
            }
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
        let shells = crate::effective_shells(&self.view.mirror);
        let names = (shells.iter()).map(|shell| shell.name.as_str());
        let Some(launch) = crate::settings::launch(names, text) else {
            return self.tell(crate::settings::NO_SHELL.into());
        };
        let change = Change {
            shell: Some(launch),
            ..Change::default()
        };
        self.set(change, intents);
    }

    /// Asks for the session's settings to change.
    pub(super) fn set(&mut self, change: Change, intents: &mut Vec<Intent>) {
        // Deferred changes asked for while a request or call runs apply at the next request.
        let deferred =
            self.lost.is_none() && change.deferred() && self.view.mirror.runtime.defers_settings;
        // What a part of the border already says needs no notice: the notice
        // is for a change nothing on the screen shows.
        if deferred && self.change_unshown(&change) {
            self.tell("taken on the next request".into());
        }

        self.tagged(|session, tag| change.into_up(session, tag), intents);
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

/// The places of the points the way to `current` passes through: the
/// branches that must be open for it to show.
fn way_to(points: &[Point], current: usize) -> Vec<usize> {
    let mut places = Vec::new();
    let mut at = points[current].parent;

    while let Some(parent) = at {
        places.push(parent);
        at = points[parent].parent;
    }
    places
}

/// Find a history node by its stable identity.
pub(super) fn find(nodes: &[Node], id: Id) -> Option<&Node> {
    nodes.iter().find_map(|node| match node.id == id {
        true => Some(node),
        false => find(&node.children, id),
    })
}
