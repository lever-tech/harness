//! What a command asks of the owner, decided once for every client.
//!
//! A command comes from a key, a menu row or a page's palette, and each
//! client shows it its own way. Whether it can go now, what the person is
//! told where it cannot, and what it says while it waits are answered here,
//! so that no two clients differ in what a command does.
use crate::settings::Change;
use lh_client::{history::Timeline, mirror::Mirror, protocol::Up, record::Seq};
use lh_core::{model::Effort, record::AGENT_MAX_LIMIT, tool::Builtin};

/// Whether a notice says what happened, or that it did not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Something happened.
    Info,
    /// Something did not: it reads in the theme's fault.
    Problem,
}

/// One thing the person is told, for a moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub severity: Severity,
    pub text: String,
}

impl Said {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            severity: Severity::Info,
            text: text.into(),
        }
    }

    pub fn problem(text: impl Into<String>) -> Self {
        Self {
            severity: Severity::Problem,
            text: text.into(),
        }
    }

    /// What was asked for and did not happen, because nobody is there to
    /// take it: `not` is what was not done.
    pub fn offline(not: &str) -> Self {
        Self::problem(format!("not {not}: there is no connection to lh"))
    }
}

/// The session a command acts on, as its client holds it.
#[derive(Clone, Copy)]
pub struct Here<'a> {
    pub mirror: &'a Mirror,
    /// Whether there is a connection to ask on.
    pub online: bool,
}

impl Here<'_> {
    fn session(&self) -> String {
        self.mirror.session().to_owned()
    }

    fn reach(&self, not: &str) -> Result<(), Said> {
        match self.online {
            true => Ok(()),
            false => Err(Said::offline(not)),
        }
    }

    /// Refreshes the context now, or at the turn's next request, which is
    /// said.
    pub fn compact(&self, tag: u64) -> Result<(Up, Option<Said>), Said> {
        self.reach("compacted")?;

        let runtime = &self.mirror.runtime;
        let waits = runtime.can_compact && runtime.defers_settings;
        let up = Up::Compact {
            tag,
            session: self.session(),
        };

        Ok((
            up,
            waits.then(|| Said::info("compacts on the next request")),
        ))
    }

    /// Keeps the provider's cache of the conversation. One is enough:
    /// `warming` is whether one this client asked for is still to answer.
    pub fn warm(&self, tag: u64, warming: bool) -> Result<Up, Said> {
        self.reach("warmed")?;
        if warming {
            return Err(Said::info("already warming"));
        }

        Ok(Up::Warm {
            tag,
            session: self.session(),
        })
    }

    /// Takes the newest queued prompt back, and says which it is: the one
    /// that would run next is the last to have waited.
    pub fn withdraw(&self) -> Result<(Up, u64), Said> {
        self.reach("withdrawn")?;

        let Some(last) = self.mirror.glance.queue.last() else {
            return Err(Said::info("there is no queued prompt to withdraw"));
        };
        let up = Up::Withdraw {
            session: self.session(),
            inputs: vec![last.id],
        };

        Ok((up, last.id))
    }

    /// Stands the conversation at `to` again. Nothing is lost by it, so
    /// nothing is asked. The words are the prompt's that stood there, which
    /// are the person's again once the owner has gone back.
    pub fn rewind(&self, tag: u64, to: Seq) -> Result<(Up, Option<String>), Said> {
        let timeline = self.mirror.history().timeline();
        let at = point_at(timeline, to).map_err(Unplaced::said)?;

        if self.mirror.status.is_some() {
            return Err(Said::info("a turn runs: go back when it ends"));
        }
        self.reach("rewound")?;

        let draft = timeline.points()[at].prompt().map(str::to_owned);
        let up = Up::Rewind {
            tag,
            session: self.session(),
            to,
        };

        Ok((up, draft))
    }

    /// Changes what the session is set to, and says where the change waits
    /// for the turn's next request.
    pub fn set(&self, tag: u64, change: Change) -> Result<(Up, Option<Said>), Said> {
        if change.model.is_some() {
            self.model()?;
        }
        self.reach("updated")?;

        let waits = change.deferred() && self.mirror.runtime.defers_settings;
        let up = change.into_up(self.session(), tag);

        Ok((up, waits.then(|| Said::info("taken on the next request"))))
    }

    /// Whether the session's model is a person's to choose: an agent runs on
    /// the one its session began with.
    pub fn model(&self) -> Result<(), Said> {
        whole(self.mirror.session())
    }

    /// The efforts the session can run at, each with what it is of it now.
    pub fn efforts(&self) -> Vec<(Effort, Standing)> {
        let mirror = self.mirror;
        let now = mirror.glance.effort.unwrap_or(Effort::Default);
        let next = crate::settings::effort_next(mirror);
        let offered = mirror.runtime.efforts.as_deref().unwrap_or(&Effort::ALL);

        (offered.iter())
            .map(|&effort| (effort, Standing::of(&effort, &now, &next)))
            .collect()
    }

    /// The efforts its agents can run at: none is the profile's own.
    pub fn agent_efforts(&self) -> Vec<(Option<Effort>, Standing)> {
        let runtime = &self.mirror.runtime;
        let now = runtime.agent_effort;
        let next = runtime.pending.agent_effort.unwrap_or(now);

        std::iter::once(None)
            .chain(Effort::ALL.into_iter().map(Some))
            .map(|effort| (effort, Standing::of(&effort, &now, &next)))
            .collect()
    }

    /// What its agents run on now, a row for each setting, in the order they
    /// are listed.
    pub fn agent_settings(&self) -> [(AgentSetting, String); 3] {
        let runtime = &self.mirror.runtime;
        let model = runtime.agent_model.as_deref().unwrap_or(OWN);
        let effort = runtime.agent_effort.map_or(OWN, |effort| effort.label());
        let max = (runtime.agent_max)
            .or(runtime.agent_max_default)
            .unwrap_or(AGENT_MAX_DEFAULT);

        [
            (AgentSetting::Model, model.to_owned()),
            (AgentSetting::Effort, effort.to_owned()),
            (AgentSetting::Max, max.to_string()),
        ]
    }

    /// What the grant holds of `tool`, each with how it is: `on`, `off`, or
    /// what it will be at the next request.
    pub fn held(&self, tool: Builtin) -> Vec<(String, bool, &'static str)> {
        let held = self.mirror.glance.held.get(&tool);

        (held.into_iter().flatten())
            .map(|name| {
                let (on, said) = crate::switch_state(self.mirror, tool, name);

                (name.clone(), on, said)
            })
            .collect()
    }
}

/// What a setting that is not chosen says.
pub const OWN: &str = "profile's own";

/// The agents that may run at once where neither the person nor an owner
/// that predates the question has said.
const AGENT_MAX_DEFAULT: u32 = 32;

/// One of the settings a session's agents run with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSetting {
    Model,
    Effort,
    Max,
}

impl AgentSetting {
    pub fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Effort => "effort",
            Self::Max => "max",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::Model => "what sub-agents run on",
            Self::Effort => "what effort sub-agents run at",
            Self::Max => "how many sub-agents may run at once",
        }
    }
}

/// How one of the values a setting can have stands: the one in force, the
/// one its next request brings, or neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Now,
    Next,
    Neither,
}

impl Standing {
    fn of<T: PartialEq>(value: &T, now: &T, next: &T) -> Self {
        if value == now {
            Self::Now
        } else if value == next {
            Self::Next
        } else {
            Self::Neither
        }
    }

    /// The word beside the value, empty where it has none.
    pub fn word(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Next => "next",
            Self::Neither => "",
        }
    }
}

/// How many agents may run at once, as the person typed it: nothing is the
/// profile's own.
pub fn agent_max(text: &str) -> Result<Option<u32>, Said> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }

    let max = text.parse().ok();
    let max = max.filter(|max| (1..=AGENT_MAX_LIMIT).contains(max));

    max.map(Some).ok_or_else(|| {
        Said::problem(format!(
            "not set: max must be 1 to {AGENT_MAX_LIMIT}, or empty for the {OWN}"
        ))
    })
}

/// Refuses what only a session a person began can be asked: its model, and
/// to be put away or deleted.
pub fn whole(session: &str) -> Result<(), Said> {
    match session.contains('/') {
        true => Err(Said::problem(format!(
            "{session}: an agent goes with the session that began it"
        ))),
        false => Ok(()),
    }
}

/// Why a point of the timeline is not one to go back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unplaced {
    /// The conversation stands there already: going back changes nothing.
    Here,
    /// The session holds no such point, or the window cannot place it.
    Unknown,
}

impl Unplaced {
    /// How this refusal reads.
    pub fn said(self) -> Said {
        match self {
            Self::Here => Said::info("already here"),
            Self::Unknown => Said::problem("not rewound: that is no point of the session shown"),
        }
    }
}

/// Which point of `timeline` going to `to` stands at, or why it is no way
/// back. Every list of points and every jump keeps this one rule, so that
/// none offers a jump another refuses.
///
/// Every point that names the state is asked, not the first of them alone.
/// That is defensive: no log written today gives two points one `to` — a
/// prompt sent where a branch ended takes that end's row rather than standing
/// beside it — and the walk is what keeps a jump open where one was written
/// that did.
pub fn point_at(timeline: &Timeline, to: Seq) -> Result<usize, Unplaced> {
    let mut why = Unplaced::Unknown;

    for (at, point) in timeline.points().iter().enumerate() {
        if point.to != to {
            continue;
        }
        // A point the window cannot place is no state to go back to: what
        // going there leaves is not for it to say.
        if !timeline.placed(at) {
            continue;
        }
        // The point the conversation is on changes nothing, and neither does
        // the one on the way to it.
        if timeline.here(at) || timeline.tip() == Some(at) {
            why = Unplaced::Here;
            continue;
        }

        return Ok(at);
    }

    Err(why)
}

#[cfg(test)]
mod tests {
    use super::{AGENT_MAX_LIMIT, Here, Said, Severity, Standing, agent_max, whole};
    use crate::settings::Change;
    use lh_client::{mirror::Mirror, protocol::Up};
    use lh_core::model::Effort;

    fn at(mirror: &Mirror) -> Here<'_> {
        Here {
            mirror,
            online: true,
        }
    }

    fn effort(effort: Effort) -> Change {
        Change {
            effort: Some(effort),
            ..Change::default()
        }
    }

    #[test]
    fn nothing_goes_without_a_connection_and_each_says_what_did_not() {
        let mirror = Mirror::new("root");
        let here = Here {
            mirror: &mirror,
            online: false,
        };
        let said = [
            here.compact(1).err(),
            here.warm(1, false).err(),
            here.withdraw().err(),
            here.set(1, effort(Effort::High)).err(),
        ];
        let not = ["compacted", "warmed", "withdrawn", "updated"];

        assert_eq!(said, not.map(|not| Some(Said::offline(not))));
    }

    #[test]
    fn a_change_that_waits_says_so_and_a_name_never_does() {
        let mut mirror = Mirror::new("root");
        mirror.runtime.defers_settings = true;
        mirror.runtime.can_compact = true;

        let (_, said) = at(&mirror).set(1, effort(Effort::High)).unwrap();
        assert_eq!(said, Some(Said::info("taken on the next request")));

        let named = Change {
            name: Some("n".into()),
            ..Change::default()
        };
        assert_eq!(at(&mirror).set(1, named).unwrap().1, None);

        let (_, said) = at(&mirror).compact(1).unwrap();
        assert_eq!(said, Some(Said::info("compacts on the next request")));
    }

    #[test]
    fn an_agent_takes_an_effort_and_no_model() {
        let mirror = Mirror::new("root/helper");
        let model = Change {
            model: Some("big".into()),
            ..Change::default()
        };

        assert_eq!(at(&mirror).set(1, model).err(), whole("root/helper").err());
        assert!(matches!(
            at(&mirror).set(1, effort(Effort::Low)),
            Ok((Up::Set { .. }, None))
        ));
    }

    #[test]
    fn a_staged_effort_is_next_and_one_staged_back_is_now_alone() {
        let mut mirror = Mirror::new("root");
        mirror.glance.effort = Some(Effort::Low);
        mirror.runtime.efforts = Some(vec![Effort::Low, Effort::High]);
        mirror.runtime.pending.effort = Some(Some(Effort::High));

        assert_eq!(
            at(&mirror).efforts(),
            [(Effort::Low, Standing::Now), (Effort::High, Standing::Next)]
        );

        mirror.runtime.pending.effort = Some(Some(Effort::Low));
        assert_eq!(
            at(&mirror).efforts(),
            [
                (Effort::Low, Standing::Now),
                (Effort::High, Standing::Neither)
            ]
        );
    }

    #[test]
    fn the_agents_cap_is_within_its_limits_or_the_profiles() {
        assert_eq!(agent_max("  "), Ok(None));
        assert_eq!(agent_max(" 1 "), Ok(Some(1)));
        assert_eq!(
            agent_max(&AGENT_MAX_LIMIT.to_string()),
            Ok(Some(AGENT_MAX_LIMIT))
        );

        for bad in ["0", "many", &(AGENT_MAX_LIMIT + 1).to_string()] {
            let said = agent_max(bad).unwrap_err();

            assert_eq!(said.severity, Severity::Problem, "{bad}");
        }
    }
}
