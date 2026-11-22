//! What a session may do, and who says so.
//!
//! A profile asks for things: rules for its calls, MCP servers, mounts,
//! profiles to start. That request is a [`Layer`]. A session a person
//! started runs under its own layer alone. A session another session
//! started runs under its own layer and under every layer of its parent, so
//! it can do only what all of them let it: it is carved out of its parent.
//!
//! Nothing is merged, and no two patterns are ever intersected. Each layer
//! answers a question alone, and the strictest answer stands.
//!
//! The one exception is the person's to write: a layer that names a profile
//! `wide` does not bind the sessions of that profile started beneath it.
//! Every other layer still does.
use crate::{
    argv::Argv,
    policy::{self, Action, Policy, Rules, Verdict},
    record::WHY_LIMIT,
    text,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Layers one session may run under: how deep carving goes.
pub(crate) const LAYERS: usize = 16;

/// A session's authority: what holds for its whole tree, and the layers
/// that bind it, its own first.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub tree: Tree,
    pub layers: Vec<Layer>,
}

/// What the person set at the root. Every session of the tree has the same,
/// whatever its layers: no child changes it, and no wide edge drops it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tree {
    /// The person allows every call: what a layer would ask is allowed, and
    /// what one denies stays denied.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto: bool,
    /// How many sessions beneath the root may be in a turn at once.
    pub running: u32,
    /// A person answers what this tree asks. Without one, a call that asks
    /// ends its turn and says so.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attended: bool,
}

/// What one profile asks for. Empty, it asks about every call and offers
/// nothing else.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Layer {
    pub profile: String,
    #[serde(skip_serializing_if = "is_default")]
    pub policy: Policy,
    /// The MCP servers, each with the tools it shows: a name, or a start
    /// ending in `*`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, Vec<String>>,
    /// The mounts `load` reads.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub mounts: BTreeSet<String>,
    /// The profiles a session may start, and whether this layer binds them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, Edge>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    /// The child runs under this layer too.
    Carved,
    /// The person lets the child out of this layer.
    Wide,
}

fn is_false(flag: &bool) -> bool {
    !flag
}

fn is_default(policy: &Policy) -> bool {
    *policy == Policy::default()
}

/// Why `profile` cannot be started where `profiles` can, for the model.
pub fn unstartable(profile: &str, profiles: &[&str]) -> String {
    let profiles = match profiles {
        [] => "no profile is available now".into(),
        names => format!("the profiles are {}", names.join(", ")),
    };

    format!("profile {profile:?} cannot be started here; {profiles}")
}

/// The strictest layer: it asks about every call.
impl Default for Grant {
    fn default() -> Self {
        Self::root(Tree::default(), Layer::default())
    }
}

impl Grant {
    /// The grant of a session a person started.
    pub fn root(tree: Tree, own: Layer) -> Self {
        Self {
            tree,
            layers: vec![own],
        }
    }

    /// A grant binds through at least one layer, and through a bounded
    /// number.
    pub fn valid(&self) -> bool {
        (1..=LAYERS).contains(&self.layers.len())
    }

    pub fn own(&self) -> &Layer {
        &self.layers[0]
    }

    /// The grant of a child that asks for `own`, started from here: its own
    /// layer, then every layer of this grant that does not name its profile
    /// wide. The words are for the model that tried.
    pub fn carve(&self, own: Layer) -> std::result::Result<Self, String> {
        let profile = own.profile.clone();
        let profile = &profile;

        if !self.starts(profile) {
            return Err(unstartable(profile, &self.profiles()));
        }

        let binds = |layer: &&Layer| layer.agents.get(profile) != Some(&Edge::Wide);
        let above = self.layers.iter().filter(binds).cloned();
        let layers: Vec<Layer> = std::iter::once(own).chain(above).collect();

        if layers.len() > LAYERS {
            return Err(format!(
                "a child here would be {} sessions deep, and {LAYERS} is the most",
                layers.len()
            ));
        }

        Ok(Self {
            tree: self.tree,
            layers,
        })
    }

    /// Whether a session of `profile` may be started: every layer names it.
    pub fn starts(&self, profile: &str) -> bool {
        self.every(|layer| layer.agents.contains_key(profile))
    }

    /// What the grant holds of the tool `tool` that a conversation may be
    /// without: the servers of `mcp`, the profiles of `agent`.
    pub fn held(&self, tool: &str) -> Option<Vec<&str>> {
        match tool {
            "mcp" => Some(self.servers()),
            "agent" => Some(self.profiles()),
            _ => None,
        }
    }

    /// The profiles that may be started.
    pub fn profiles(&self) -> Vec<&str> {
        self.named(|layer| layer.agents.keys())
    }

    /// Whether `server` may be reached, and `tool` of it when one is named:
    /// every layer shows it.
    pub fn shows(&self, server: &str, tool: Option<&str>) -> bool {
        self.every(|layer| {
            let Some(patterns) = layer.servers.get(server) else {
                return false;
            };
            let Some(tool) = tool else {
                return true;
            };

            patterns
                .iter()
                .any(|pattern| match pattern.strip_suffix('*') {
                    Some(start) => tool.starts_with(start),
                    None => pattern == tool,
                })
        })
    }

    /// The servers that may be reached.
    pub fn servers(&self) -> Vec<&str> {
        self.named(|layer| layer.servers.keys())
    }

    /// Whether `load` may read from `mount`: every layer has it.
    pub fn reads(&self, mount: &str) -> bool {
        self.every(|layer| layer.mounts.contains(mount))
    }

    /// The mounts `load` may read.
    pub fn mounts(&self) -> Vec<&str> {
        self.named(|layer| layer.mounts.iter())
    }

    fn every(&self, allows: impl Fn(&Layer) -> bool) -> bool {
        self.layers.iter().all(allows)
    }

    /// The names of the own layer that every other layer has too.
    fn named<'a, I>(&'a self, names: impl Fn(&'a Layer) -> I) -> Vec<&'a str>
    where
        I: Iterator<Item = &'a String>,
    {
        let above = &self.layers[1..];
        let shared = |name: &&String| {
            above
                .iter()
                .all(|layer| names(layer).any(|other| other == *name))
        };

        names(self.own())
            .filter(shared)
            .map(String::as_str)
            .collect()
    }

    /// Asks every layer's rules of `tool` about a call whose text is
    /// `text`. A `discovery` call, which only lists or describes, is allowed
    /// by a layer none of whose rules match it. Under the person's `auto`,
    /// what would ask is allowed, and what is denied stays denied.
    pub fn gate(&self, tool: &str, text: &str, discovery: bool) -> Gate {
        let mut gate = Gate {
            found: Vec::new(),
            programs: Vec::new(),
            auto: self.tree.auto,
        };

        for (index, layer) in self.layers.iter().enumerate() {
            let matched = layer.policy.rules(tool).decide(text);
            let number = index as u32;

            if discovery && matched.is_none() {
                gate.found.push(Finding::allowed(number));
                continue;
            }

            let mut why = policy::describe(tool, matched);
            if self.layers.len() > 1 {
                why = format!("{}: {why}", layer.profile);
            }

            let finding = Finding {
                layer: number,
                rule: matched.map(|(rule, _)| rule as u32),
                action: Action::Ask,
                why: Some(text::prefix(&why, WHY_LIMIT).into()),
                reason: None,
            };

            match Rules::verdict(matched) {
                Verdict::Action(action) => gate.found.push(Finding {
                    action: *action,
                    ..finding
                }),
                Verdict::Program(program) => gate.programs.push((finding, program.clone())),
            }
        }

        // A deny no program can lift: none is asked.
        if gate.denied() {
            gate.programs.clear();
        }
        gate.programs.reverse();
        gate
    }
}

/// One layer's answer about a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The layer's place in the grant, the session's own being 0.
    pub layer: u32,
    /// The number from 1 of its rule that decided, if one did.
    pub rule: Option<u32>,
    pub action: Action,
    /// Which rule decided and how, with a program's reason for an ask, and
    /// the person's `auto` where it allowed what asked.
    pub why: Option<String>,
    /// A program's reason for a deny, which the model reads.
    pub reason: Option<String>,
}

impl Finding {
    /// Allowed with no rule consulted.
    pub(crate) fn allowed(layer: u32) -> Self {
        Self {
            layer,
            rule: None,
            action: Action::Allow,
            why: None,
            reason: None,
        }
    }
}

/// A call on its way through the layers. The rules that are plain actions
/// have answered; the programs are asked one at a time, own layer first,
/// until one denies or all have ruled.
#[derive(Debug)]
pub struct Gate {
    found: Vec<Finding>,
    /// The programs still to ask, the next one last.
    programs: Vec<(Finding, Argv)>,
    /// The person's `auto`: what would ask is allowed, a deny stands.
    auto: bool,
}

impl Gate {
    /// The program to ask now. `None`: the call is decided.
    pub fn program(&self) -> Option<&Argv> {
        self.programs.last().map(|(_, program)| program)
    }

    /// The program asked has ruled, perhaps with a reason.
    pub fn ruled(&mut self, action: Action, reason: Option<String>) {
        let Some((mut finding, _)) = self.programs.pop() else {
            return;
        };
        finding.action = action;

        match (action, reason) {
            // What the program said goes with the rule.
            (Action::Ask, Some(reason)) => {
                let rule = finding.why.take().unwrap_or_default();
                let why = format!("{rule}; {reason}");
                finding.why = Some(text::prefix(&why, WHY_LIMIT).into());
            }
            (Action::Deny, reason) => finding.reason = reason,
            _ => {}
        }

        self.found.push(finding);

        if self.denied() {
            self.programs.clear();
        }
    }

    fn denied(&self) -> bool {
        (self.found.iter()).any(|finding| finding.action == Action::Deny)
    }

    /// What the layers say together: the strictest answer, and of several
    /// as strict the one nearest the session. Under the person's `auto` an
    /// ask is allowed, whether a rule, a program or no rule at all asked it;
    /// a deny is never lifted.
    pub fn decision(&self) -> Finding {
        let strictness = |finding: &&Finding| {
            let rank = match finding.action {
                Action::Allow => 0,
                Action::Ask => 1,
                Action::Deny => 2,
            };
            (rank, std::cmp::Reverse(finding.layer))
        };
        let strictest = self.found.iter().max_by_key(strictness);

        let mut finding = strictest.expect("a grant has a layer").clone();
        if self.auto && finding.action == Action::Ask {
            finding.action = Action::Allow;

            let why = match finding.why.take() {
                Some(why) => format!("{why}; allowed by --auto"),
                None => "allowed by --auto".into(),
            };
            finding.why = Some(text::prefix(&why, WHY_LIMIT).into());
        }
        finding
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn layer(value: Value) -> Layer {
        serde_json::from_value(value).unwrap()
    }

    fn tree() -> Tree {
        Tree {
            auto: false,
            running: 4,
            attended: false,
        }
    }

    /// A lead that may start `dev` and `ops`, and a `dev` beneath it.
    fn lead() -> Grant {
        Grant::root(
            tree(),
            layer(json!({
                "profile": "lead",
                "policy": {"shell": {"git .*": "allow", "git push.*": "deny"}},
                "servers": {"jira": ["get_*"], "wiki": ["*"]},
                "mounts": ["skills", "notes"],
                "agents": {"dev": "carved", "ops": "wide", "review": "carved"},
            })),
        )
    }

    fn dev() -> Layer {
        layer(json!({
            "profile": "dev",
            "policy": {"shell": "allow"},
            "servers": {"jira": ["*"], "slack": ["*"]},
            "mounts": ["skills", "private"],
            "agents": {"review": "carved", "dev": "carved", "ops": "carved"},
        }))
    }

    #[test]
    fn a_grant_is_written_as_it_is_read_with_its_rules_in_order() {
        let grant = lead().carve(dev()).unwrap();
        let line = serde_json::to_string(&grant).unwrap();
        let read: Grant = serde_json::from_str(&line).unwrap();

        assert_eq!(read, grant);
        assert!(line.contains(r#"{"git .*":"allow","git push.*":"deny"}"#));
        assert!(line.contains(r#""shell":"allow""#));

        // The last matching rule decides, so the order is the meaning.
        let gate = read.gate("shell", "git push origin", false);
        assert_eq!(gate.decision().action, Action::Deny);
    }

    #[test]
    fn a_child_can_do_only_what_every_layer_lets_it() {
        let lead = lead();
        let child = lead.carve(dev()).unwrap();

        assert_eq!(child.tree, lead.tree);
        assert_eq!(child.layers.len(), 2);

        // Its own profile shows every jira tool and slack; the lead's does not.
        assert!(child.shows("jira", Some("get_issue")));
        assert!(!child.shows("jira", Some("delete_issue")));
        assert!(!child.shows("slack", None));
        assert!(!child.shows("wiki", None));
        assert_eq!(child.servers(), ["jira"]);

        assert!(child.reads("skills"));
        assert!(!child.reads("private") && !child.reads("notes"));
        assert_eq!(child.mounts(), ["skills"]);

        // `dev` names itself, and the lead names `dev`.
        assert_eq!(child.profiles(), ["dev", "ops", "review"]);
        assert!(!lead.starts("stranger"));

        let refused = lead.carve(layer(json!({"profile": "stranger"})));
        assert_eq!(
            refused.unwrap_err(),
            "profile \"stranger\" cannot be started here; the profiles are dev, ops, review"
        );
    }

    #[test]
    fn the_strictest_layer_decides_and_the_nearest_of_equals() {
        let child = lead().carve(dev()).unwrap();

        // The child's own rule allows everything; the lead's denies a push.
        let push = child.gate("shell", "git push", false).decision();
        assert_eq!(
            (push.layer, push.rule, push.action),
            (1, Some(2), Action::Deny)
        );
        assert_eq!(
            push.why.as_deref(),
            Some("lead: shell rule 2 \"git push.*\": deny")
        );

        // No rule of the lead matches: it asks, whatever the child allows.
        let make = child.gate("shell", "make", false).decision();
        assert_eq!((make.layer, make.rule, make.action), (1, None, Action::Ask));

        // Both allow: the record names the session's own rule.
        let status = child.gate("shell", "git status", false).decision();
        assert_eq!((status.layer, status.action), (0, Action::Allow));
        assert_eq!(
            status.why.as_deref(),
            Some("dev: shell rule for every call: allow")
        );

        // One layer says it as before, with no profile before the rule.
        let alone = lead().gate("shell", "git status", false).decision();
        assert_eq!(alone.why.as_deref(), Some("shell rule 1 \"git .*\": allow"));

        // A rule is of a tool by its name, also of a shell only the child
        // has: the lead's rules for `db` bind the child's `db`.
        let mut lead = lead();
        let rules = json!({"db": {"select .*": "allow", "drop .*": "deny"}});
        lead.layers[0].policy = serde_json::from_value(rules).unwrap();

        let own = layer(json!({"profile": "dev", "policy": {"db": "allow"}}));
        let child = lead.carve(own).unwrap();
        let decided = |text: &str| {
            let decision = child.gate("db", text, false).decision();

            (decision.layer, decision.action)
        };

        assert_eq!(decided("drop table t"), (1, Action::Deny));
        assert_eq!(decided("select 1"), (0, Action::Allow));
        assert_eq!(decided("vacuum"), (1, Action::Ask));
    }

    #[test]
    fn a_wide_edge_drops_only_the_layers_that_name_it_wide() {
        let lead = lead();
        let dev = lead.carve(dev()).unwrap();
        let ops = layer(json!({"profile": "ops", "policy": {"shell": "allow"}}));

        // From the lead, which names it wide: its own authority alone.
        let wide = lead.carve(ops.clone()).unwrap();
        assert_eq!(wide.layers.len(), 1);
        assert_eq!(wide.tree, lead.tree);
        let push = wide.gate("shell", "git push", false).decision();
        assert_eq!(push.action, Action::Allow);

        // From `dev`, which names it carved: `dev` binds it, the lead still
        // does not.
        let under = dev.carve(ops).unwrap();
        let profiles: Vec<_> = under.layers.iter().map(|l| l.profile.as_str()).collect();
        assert_eq!(profiles, ["ops", "dev"]);
    }

    #[test]
    fn carving_ends_at_a_bounded_depth() {
        let mut grant = lead().carve(dev()).unwrap();
        let mut deepest = Ok(());

        for _ in 0..LAYERS {
            match grant.carve(dev()) {
                Ok(child) => grant = child,
                Err(why) => {
                    deepest = Err(why);
                    break;
                }
            }
        }

        assert_eq!(grant.layers.len(), LAYERS);
        assert!(grant.valid());
        assert_eq!(
            deepest.unwrap_err(),
            "a child here would be 17 sessions deep, and 16 is the most"
        );
    }

    fn programs() -> Grant {
        let own = layer(json!({
            "profile": "dev",
            "policy": {"shell": {".*": ["/bin/own"]}},
            "agents": {},
        }));
        let parent = layer(json!({
            "profile": "lead",
            "policy": {"shell": {".*": ["/bin/lead"], "rm .*": "deny"}},
            "agents": {"dev": "carved"},
        }));

        Grant::root(tree(), parent).carve(own).unwrap()
    }

    #[test]
    fn programs_are_asked_one_at_a_time_and_never_about_a_denied_call() {
        let grant = programs();

        let denied = grant.gate("shell", "rm -rf /", false);
        assert!(denied.program().is_none());
        assert_eq!(denied.decision().layer, 1);

        let mut gate = grant.gate("shell", "ls", false);
        assert_eq!(gate.program().unwrap().words(), ["/bin/own"]);
        gate.ruled(Action::Allow, None);
        assert_eq!(gate.program().unwrap().words(), ["/bin/lead"]);
        gate.ruled(Action::Ask, Some("look at it".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (1, Action::Ask));
        assert_eq!(
            decision.why.as_deref(),
            Some("lead: shell rule 1 \".*\": program [\"/bin/lead\"]; look at it")
        );

        // The first program's deny ends it: the second is not asked.
        let mut gate = grant.gate("shell", "ls", false);
        gate.ruled(Action::Deny, Some("not here".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Deny));
        assert_eq!(decision.reason.as_deref(), Some("not here"));
    }

    #[test]
    fn auto_promotes_an_ask_and_never_lifts_a_deny_of_any_layer() {
        let mut opened = lead();
        opened.tree.auto = true;
        let child = opened.carve(dev()).unwrap();

        // The child's own rule allows everything; the lead's denies a push,
        // and no tree value lifts a deny.
        let push = child.gate("shell", "git push", false).decision();
        assert_eq!(
            (push.layer, push.rule, push.action),
            (1, Some(2), Action::Deny)
        );

        // No rule of the lead matches: it asks, and what asked is allowed.
        let make = child.gate("shell", "make", false).decision();
        assert_eq!(
            (make.layer, make.rule, make.action),
            (1, None, Action::Allow)
        );
        assert_eq!(
            make.why.as_deref(),
            Some("lead: no shell rule matches: ask; allowed by --auto")
        );

        // A rule that asks is promoted the same way, and the record keeps
        // the rule that asked.
        let mut asked = opened.clone();
        asked.layers[0].policy =
            serde_json::from_value(json!({"shell": {"make .*": "ask"}})).unwrap();

        let child = asked.carve(dev()).unwrap();
        let make = child.gate("shell", "make all", false).decision();
        assert_eq!(
            (make.layer, make.rule, make.action),
            (1, Some(1), Action::Allow)
        );
        assert_eq!(
            make.why.as_deref(),
            Some("lead: shell rule 1 \"make .*\": ask; allowed by --auto")
        );

        // One layer says it as before, with no profile before the rule.
        let alone = asked.gate("shell", "make all", false).decision();
        assert_eq!(
            alone.why.as_deref(),
            Some("shell rule 1 \"make .*\": ask; allowed by --auto")
        );

        // It is the tree's: a child has it from its parent, layers or none.
        assert!(!lead().carve(dev()).unwrap().tree.auto);
        assert!(opened.carve(dev()).unwrap().tree.auto);
    }

    #[test]
    fn auto_asks_every_program_and_lifts_only_its_ask() {
        let mut grant = programs();
        grant.tree.auto = true;

        // Every program is asked, as it is without auto: an ask is allowed.
        let mut gate = grant.gate("shell", "ls", false);
        assert_eq!(gate.program().unwrap().words(), ["/bin/own"]);
        gate.ruled(Action::Ask, None);
        assert_eq!(gate.program().unwrap().words(), ["/bin/lead"]);
        gate.ruled(Action::Ask, Some("look at it".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Allow));
        assert_eq!(
            decision.why.as_deref(),
            Some("dev: shell rule 1 \".*\": program [\"/bin/own\"]; allowed by --auto")
        );

        // A program's deny is never lifted, and the asking ends there.
        let mut gate = grant.gate("shell", "ls", false);
        gate.ruled(Action::Ask, None);
        gate.ruled(Action::Deny, Some("not here".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (1, Action::Deny));
        assert_eq!(decision.reason.as_deref(), Some("not here"));
    }

    #[test]
    fn a_discovery_call_is_allowed_by_a_layer_no_rule_of_which_matches() {
        let quiet = Grant::root(tree(), layer(json!({"profile": "a"})));
        let listed = quiet.gate("mcp", "jira", true).decision();
        assert_eq!(listed, Finding::allowed(0));

        let called = quiet.gate("mcp", "jira get_issue", false).decision();
        assert_eq!(called.action, Action::Ask);

        let strict = Grant::root(
            tree(),
            layer(json!({"profile": "a", "policy": {"mcp": {"jira.*": "deny"}}})),
        );
        let listed = strict.gate("mcp", "jira", true).decision();
        assert_eq!(listed.action, Action::Deny);
    }

    #[test]
    fn the_default_grant_asks_about_everything_and_offers_nothing() {
        let grant = Grant::default();

        assert!(grant.valid());
        assert_eq!(
            grant.gate("shell", "true", false).decision().action,
            Action::Ask
        );
        assert!(!grant.shows("jira", None) && !grant.reads("skills") && !grant.starts("dev"));

        let empty = Grant {
            tree: Tree::default(),
            layers: Vec::new(),
        };
        assert!(!empty.valid());
    }
}
