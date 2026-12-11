//! What a session may do, and who says so.
//!
//! A profile asks for things: rules for its calls, MCP servers, mounts,
//! profiles to start. That request is a [`Layer`]. A session runs under its
//! own layer alone: the servers it reaches, the mounts it reads, the
//! profiles it starts and the rules its calls meet are its own profile's,
//! and no other's.
//!
//! A session another session started keeps its own layer first and its
//! parent's layers after it, so its log says it was carved out of its
//! parent and how deep it stands. Those layers decide nothing of what it
//! may do: they only bound how deep carving goes. What a parent keeps is
//! the power to start the child at all, and the values of its tree.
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

/// A session's authority: the values that hold for its whole tree, and the
/// layers of the profiles it was carved from, its own first. The first alone
/// decides what it may do; those after it say how deep it stands.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub tree: Tree,
    pub layers: Vec<Layer>,
}

/// What the person set at the root. Every session of the tree has the same,
/// whatever its layers: no child changes it.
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
    /// The profiles a session may start, each under the name this layer
    /// shows it by.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub agents: BTreeSet<String>,
    /// The `agents` names that shadow another profile: the name, and the
    /// profile that runs. A name absent here runs the profile of its own name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_targets: BTreeMap<String, String>,
}

impl Layer {
    /// The profile the name `name` starts: the one this layer's alias
    /// shadows, or `name` itself.
    pub fn target<'a>(&'a self, name: &'a str) -> &'a str {
        self.agent_targets.get(name).map_or(name, String::as_str)
    }

    /// Whether this layer lets a session start `profile`, named either as
    /// its own profile shows it — the name a model is told and calls by —
    /// or as the profile that name runs, which is how a child asks to be
    /// carved. A plain name is its own profile, so one list says both.
    fn starts(&self, profile: &str) -> bool {
        self.agents.contains(profile)
            || self
                .agent_targets
                .values()
                .any(|shadowed| shadowed == profile)
    }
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

/// The grant of an empty own layer, which asks about every call.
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
    /// layer, then every layer of this grant, which decide nothing of what it
    /// may do and say only how deep it stands. This layer must still start
    /// the profile asked for, and no session goes deeper than [`LAYERS`]. The
    /// words are for the model that tried.
    pub fn carve(&self, own: Layer) -> std::result::Result<Self, String> {
        if !self.starts(&own.profile) {
            return Err(unstartable(&own.profile, &self.profiles()));
        }

        let layers: Vec<Layer> = std::iter::once(own)
            .chain(self.layers.iter().cloned())
            .collect();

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

    /// Whether a session of `profile` may be started: this session's own
    /// layer names it, itself or shadowed under one of its own names.
    pub fn starts(&self, profile: &str) -> bool {
        self.layers.first().is_some_and(|own| own.starts(profile))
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

    /// The profiles that may be started, each by the name the session's own
    /// layer shows it under.
    pub fn profiles(&self) -> Vec<&str> {
        self.layers
            .first()
            .map(|own| own.agents.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Whether `server` may be reached, and `tool` of it when one is named:
    /// resolved from this session's own configured layer, independent of
    /// parent layers' `mcp` lists.
    pub fn shows(&self, server: &str, tool: Option<&str>) -> bool {
        let Some(layer) = self.layers.first() else {
            return false;
        };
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
    }

    /// The servers that may be reached by this session's own configured layer.
    pub fn servers(&self) -> Vec<&str> {
        self.layers
            .first()
            .map(|layer| layer.servers.keys().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Whether `load` may read from `mount`: this session's own layer has it.
    pub fn reads(&self, mount: &str) -> bool {
        self.layers
            .first()
            .is_some_and(|own| own.mounts.contains(mount))
    }

    /// The mounts `load` may read: those of this session's own layer.
    pub fn mounts(&self) -> Vec<&str> {
        self.layers
            .first()
            .map(|own| own.mounts.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Asks this session's own layer its rules of `tool` about a call whose
    /// text is `text`. No layer above it votes: what a parent's profile says
    /// of a call is its own business. A `discovery` call, which only lists or
    /// describes, is allowed when no rule matches it. Under the person's
    /// `auto`, what would ask is allowed, and what is denied stays denied.
    pub fn gate(&self, tool: &str, text: &str, discovery: bool) -> Gate {
        let mut gate = Gate {
            found: None,
            program: None,
            auto: self.tree.auto,
        };

        let Some(own) = self.layers.first() else {
            return gate;
        };

        let matched = own.policy.rules(tool).decide(text);
        if discovery && matched.is_none() {
            gate.found = Some(Finding::allowed());

            return gate;
        }

        let finding = Finding {
            layer: 0,
            rule: matched.map(|(rule, _)| rule as u32),
            action: Action::Ask,
            why: Some(text::prefix(&policy::describe(tool, matched), WHY_LIMIT).into()),
            reason: None,
        };

        match Rules::verdict(matched) {
            // A deny is no program's to lift, so none is asked.
            Verdict::Action(action) => {
                gate.found = Some(Finding {
                    action: *action,
                    ..finding
                });
            }
            Verdict::Program(program) => gate.program = Some((finding, program.clone())),
        }

        gate
    }
}

/// The own layer's answer about a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// The layer's place in the grant: always the session's own, 0.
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
    pub(crate) fn allowed() -> Self {
        Self {
            layer: 0,
            rule: None,
            action: Action::Allow,
            why: None,
            reason: None,
        }
    }
}

/// A call on its way through the session's own layer. Its rules that are
/// plain actions have answered, or its one program is asked and has not
/// ruled yet.
#[derive(Debug)]
pub struct Gate {
    /// The own layer's answer, once it stands.
    found: Option<Finding>,
    /// The own layer's program, until it rules.
    program: Option<(Finding, Argv)>,
    /// The person's `auto`: what would ask is allowed, a deny stands.
    auto: bool,
}

impl Gate {
    /// The program to ask now. `None`: the call is decided.
    pub fn program(&self) -> Option<&Argv> {
        self.program.as_ref().map(|(_, program)| program)
    }

    /// The program asked has ruled, perhaps with a reason.
    pub fn ruled(&mut self, action: Action, reason: Option<String>) {
        let Some((mut finding, _)) = self.program.take() else {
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

        self.found = Some(finding);
    }

    /// What the own layer says: its answer. Under the person's `auto` an ask
    /// is allowed, whether a rule, a program or no rule at all asked it; a
    /// deny is never lifted.
    pub fn decision(&self) -> Finding {
        let mut finding = self.found.clone().expect("a grant has a layer");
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

    /// A lead that may start `dev`, `ops` and `review`, and the `dev` its
    /// sessions start.
    fn lead() -> Grant {
        Grant::root(
            tree(),
            layer(json!({
                "profile": "lead",
                "policy": {"shell": {"git .*": "allow", "git push.*": "deny"}},
                "servers": {"jira": ["get_*"], "wiki": ["*"]},
                "mounts": ["skills", "notes"],
                "agents": ["dev", "ops", "review"],
            })),
        )
    }

    fn dev() -> Layer {
        layer(json!({
            "profile": "dev",
            "policy": {"shell": "allow"},
            "servers": {"jira": ["*"], "slack": ["*"]},
            "mounts": ["skills", "private"],
            "agents": ["review", "dev", "ops"],
        }))
    }

    #[test]
    fn a_grant_is_written_as_it_is_read_with_its_rules_in_order() {
        // A carved grant keeps its layers, though only the first decides.
        let grant = lead().carve(dev()).unwrap();
        let line = serde_json::to_string(&grant).unwrap();
        let read: Grant = serde_json::from_str(&line).unwrap();

        assert_eq!(read, grant);
        assert_eq!(read.layers.len(), 2);
        assert!(line.contains(r#"{"git .*":"allow","git push.*":"deny"}"#));
        assert!(line.contains(r#""shell":"allow""#));

        // The last matching rule decides, so the order is the meaning.
        let gate = lead().gate("shell", "git push origin", false);
        assert_eq!(gate.decision().action, Action::Deny);
    }

    #[test]
    fn a_child_does_what_its_own_layer_lets_it() {
        let lead = lead();
        let child = lead.carve(dev()).unwrap();

        // The tree crosses, and so does how deep the child stands.
        assert_eq!(child.tree, lead.tree);
        assert_eq!(child.layers.len(), 2);

        // Servers, mounts and profiles are its own profile's, neither
        // narrowed nor widened by the lead's.
        assert!(child.shows("jira", Some("get_issue")));
        assert!(child.shows("jira", Some("delete_issue")));
        assert!(child.shows("slack", None));
        assert!(!child.shows("wiki", None), "nothing the lead shows alone");
        assert_eq!(child.servers(), ["jira", "slack"]);

        assert!(child.reads("private"), "the lead has no say in this");
        assert!(child.reads("skills"));
        assert!(!child.reads("notes"), "the lead's own is not the child's");
        assert_eq!(child.mounts(), ["private", "skills"]);

        // `dev`, `ops` and `review` are what the child's own layer names.
        assert_eq!(child.profiles(), ["dev", "ops", "review"]);
        assert!(!lead.starts("stranger"));

        let refused = lead.carve(layer(json!({"profile": "stranger"})));
        assert_eq!(
            refused.unwrap_err(),
            "profile \"stranger\" cannot be started here; the profiles are dev, ops, review"
        );
    }

    /// A lead that starts `review` under the name `builder`, and `ops` by
    /// its own name, as a file that shadows one agent would say.
    fn shadowing() -> Grant {
        Grant::root(
            tree(),
            layer(json!({
                "profile": "lead",
                "agents": ["builder", "ops"],
                "agent_targets": {"builder": "review"},
            })),
        )
    }

    #[test]
    fn a_shadowing_layer_starts_the_name_it_shows_and_the_profile_that_runs() {
        let lead = shadowing();

        // The machine asks about the name its model called, and it is a
        // name this layer has.
        assert!(lead.starts("builder"));
        assert!(lead.starts("ops"));

        // The daemon hands `carve` the profile that name runs.
        let child = lead.carve(layer(json!({"profile": "review"}))).unwrap();
        assert_eq!(child.layers.len(), 2);
        assert!(lead.starts("review"));

        // A profile no name of this layer shows or runs is refused, and
        // the model is offered the names it can use.
        assert!(!lead.starts("stranger"));
        assert_eq!(
            lead.carve(layer(json!({"profile": "stranger"})))
                .unwrap_err(),
            "profile \"stranger\" cannot be started here; the profiles are builder, ops"
        );
    }

    #[test]
    fn a_child_is_offered_the_names_of_its_own_layer() {
        let lead = shadowing();
        let reviewer = layer(json!({
            "profile": "review",
            "agents": ["worker"],
            "agent_targets": {"worker": "ops"},
        }));
        let child = lead.carve(reviewer).unwrap();

        // `worker` is the child's own name for the profile it starts, so it
        // is offered as the child's model reads it; the profile behind the
        // name is the one `carve` is asked for.
        assert_eq!(child.profiles(), ["worker"]);
        assert!(child.starts("ops"));
    }

    #[test]
    fn a_child_speaks_its_own_names_the_lead_speaks_its_own() {
        let lead = shadowing();
        // The child names `review` under `worker`, and names `dev` too: the
        // lead reaches neither by those names.
        let reviewer = layer(json!({
            "profile": "review",
            "agents": ["worker", "dev"],
            "agent_targets": {"worker": "review"},
        }));
        let child = lead.carve(reviewer).unwrap();

        // What the child offers is what its own layer names, whatever the
        // lead names or shadows.
        assert_eq!(child.profiles(), ["dev", "worker"]);
        assert!(child.starts("dev"));
        assert_eq!(child.layers[0].target("worker"), "review");

        // The lead's alias adds no name to the child's, and the lead keeps
        // only the names it made.
        assert!(!child.profiles().contains(&"builder"));
        assert_eq!(lead.profiles(), ["builder", "ops"]);
    }

    #[test]
    fn a_layer_without_shadowing_is_written_and_read_as_it_was() {
        // An old session log has no `agent_targets` at all.
        let plain: Layer = serde_json::from_str(
            r#"{"profile":"dev","agents":["review"],"policy":{"shell":"allow"}}"#,
        )
        .unwrap();
        assert!(plain.agent_targets.is_empty());
        assert_eq!(plain.target("review"), "review");
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("agent_targets")
        );

        // A shadowing layer keeps it, and reads back whole.
        let shadowed: Layer = serde_json::from_str(
            r#"{"profile":"lead","agents":["builder"],"agent_targets":{"builder":"review"}}"#,
        )
        .unwrap();
        assert_eq!(shadowed.target("builder"), "review");
        let line = serde_json::to_string(&shadowed).unwrap();
        assert!(
            line.contains(r#""agent_targets":{"builder":"review"}"#),
            "{line}"
        );
        assert_eq!(serde_json::from_str::<Layer>(&line).unwrap(), shadowed);
    }

    #[test]
    fn only_the_sessions_own_layer_decides_its_calls() {
        let child = lead().carve(dev()).unwrap();

        // The child's own rule allows every command, so every call is
        // allowed, though the lead's profile denies a push and asks of what
        // it has no rule for.
        for text in ["git push", "make", "git status"] {
            let decided = child.gate("shell", text, false).decision();
            assert_eq!(
                (decided.layer, decided.action),
                (0, Action::Allow),
                "{text}"
            );
        }
        assert_eq!(
            child.gate("shell", "make", false).decision().why.as_deref(),
            Some("shell rule for every call: allow")
        );

        // One layer says it as before.
        let alone = lead().gate("shell", "git status", false).decision();
        assert_eq!(alone.why.as_deref(), Some("shell rule 1 \"git .*\": allow"));

        // A deny the own layer writes stands, and the record keeps its rule.
        let own = layer(json!({"profile": "dev", "policy": {"shell": {"rm .*": "deny"}}}));
        let child = lead().carve(own).unwrap();
        let denied = child.gate("shell", "rm -rf /", false).decision();
        assert_eq!(
            (denied.layer, denied.rule, denied.action),
            (0, Some(1), Action::Deny)
        );

        // A tool only the child has: no rule of the lead's for `db` reaches it.
        let mut lead = lead();
        let rules = json!({"db": {"select .*": "allow", "drop .*": "deny"}});
        lead.layers[0].policy = serde_json::from_value(rules).unwrap();

        let own = layer(json!({"profile": "dev", "policy": {"db": "allow"}}));
        let child = lead.carve(own).unwrap();
        let decided = |text: &str| {
            let decision = child.gate("db", text, false).decision();

            (decision.layer, decision.action)
        };

        assert_eq!(decided("drop table t"), (0, Action::Allow));
        assert_eq!(decided("select 1"), (0, Action::Allow));
        assert_eq!(decided("vacuum"), (0, Action::Allow));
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
            "policy": {"shell": {".*": ["/bin/own"], "rm .*": "deny"}},
            "agents": [],
        }));
        let parent = layer(json!({
            "profile": "lead",
            "policy": {"shell": {".*": ["/bin/lead"]}},
            "agents": ["dev"],
        }));

        Grant::root(tree(), parent).carve(own).unwrap()
    }

    #[test]
    fn the_own_program_is_asked_and_never_about_a_denied_call() {
        let grant = programs();

        let denied = grant.gate("shell", "rm -rf /", false);
        assert!(denied.program().is_none());
        assert_eq!(denied.decision().layer, 0);
        assert_eq!(denied.decision().action, Action::Deny);

        let mut gate = grant.gate("shell", "ls", false);
        assert_eq!(gate.program().unwrap().words(), ["/bin/own"]);
        gate.ruled(Action::Ask, Some("look at it".into()));
        assert!(gate.program().is_none(), "no program of the lead's follows");

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Ask));
        assert_eq!(
            decision.why.as_deref(),
            Some("shell rule 1 \".*\": program [\"/bin/own\"]; look at it")
        );

        // Its deny ends it, with its reason.
        let mut gate = grant.gate("shell", "ls", false);
        gate.ruled(Action::Deny, Some("not here".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Deny));
        assert_eq!(decision.reason.as_deref(), Some("not here"));
    }

    #[test]
    fn auto_lifts_an_ask_of_the_own_layer_and_never_its_deny() {
        let mut opened = lead();
        opened.tree.auto = true;

        let own = layer(json!({
            "profile": "dev",
            "policy": {"shell": {"make .*": "ask", "rm .*": "deny"}},
        }));
        let child = opened.carve(own).unwrap();

        // The lead's deny of a push is not the child's to meet.
        let push = child.gate("shell", "git push", false).decision();
        assert_eq!((push.layer, push.action), (0, Action::Allow));

        // The child's own deny stands: no tree value lifts a deny.
        let rm = child.gate("shell", "rm -rf /", false).decision();
        assert_eq!((rm.layer, rm.rule, rm.action), (0, Some(2), Action::Deny));

        // A rule of its own that asks is promoted, and the record keeps the
        // rule that asked.
        let make = child.gate("shell", "make all", false).decision();
        assert_eq!(
            (make.layer, make.rule, make.action),
            (0, Some(1), Action::Allow)
        );
        assert_eq!(
            make.why.as_deref(),
            Some("shell rule 1 \"make .*\": ask; allowed by --auto")
        );

        // One layer says it as before, and no rule at all asks the same way.
        let alone = opened.gate("shell", "make all", false).decision();
        assert_eq!(
            alone.why.as_deref(),
            Some("no shell rule matches: ask; allowed by --auto")
        );

        // It is the tree's: a child has it from its parent, layers or none.
        assert!(!lead().carve(dev()).unwrap().tree.auto);
        assert!(opened.carve(dev()).unwrap().tree.auto);
    }

    #[test]
    fn auto_asks_the_own_program_and_lifts_only_its_ask() {
        let mut grant = programs();
        grant.tree.auto = true;

        // The program is asked as it is without auto: an ask is allowed.
        let mut gate = grant.gate("shell", "ls", false);
        assert_eq!(gate.program().unwrap().words(), ["/bin/own"]);
        gate.ruled(Action::Ask, Some("look at it".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Allow));
        assert_eq!(
            decision.why.as_deref(),
            Some("shell rule 1 \".*\": program [\"/bin/own\"]; look at it; allowed by --auto")
        );

        // A program's deny is never lifted.
        let mut gate = grant.gate("shell", "ls", false);
        gate.ruled(Action::Deny, Some("not here".into()));
        assert!(gate.program().is_none());

        let decision = gate.decision();
        assert_eq!((decision.layer, decision.action), (0, Action::Deny));
        assert_eq!(decision.reason.as_deref(), Some("not here"));
    }

    #[test]
    fn a_discovery_call_is_allowed_when_no_rule_of_the_own_layer_matches() {
        let quiet = Grant::root(tree(), layer(json!({"profile": "a"})));
        let listed = quiet.gate("mcp", "jira", true).decision();
        assert_eq!(listed, Finding::allowed());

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

        // A grant binding through nothing trusts no layer that is not there.
        assert!(!empty.shows("jira", None) && !empty.reads("skills") && !empty.starts("dev"));
        assert!(empty.servers().is_empty() && empty.mounts().is_empty());
        assert!(empty.profiles().is_empty());
    }
}
