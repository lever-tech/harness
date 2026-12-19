//! Whole-configuration diagnostics, kept as ordinary errors until presentation.
use crate::{
    prompts::Prompts,
    read, schema,
    settings::Profile,
    tree::{At, Found, Tree, scalar},
};
use lh_core::error::{Error, Result};
use lh_core::tool::Builtin;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub struct Check {
    pub errors: Vec<Error>,
    pub keys: BTreeMap<String, String>,
    checked: usize,
    listed: usize,
}

impl Check {
    pub fn failed(error: Error) -> Self {
        Self {
            errors: vec![error],
            keys: BTreeMap::new(),
            checked: 0,
            listed: 0,
        }
    }

    pub fn report(&self, debug: bool) -> String {
        let mut out = self
            .errors
            .iter()
            .map(|error| format!("lh: {}", error.report(debug)))
            .collect::<Vec<_>>()
            .join("\n\n");
        if !out.is_empty() {
            out += "\n\n";
        }
        let count = |n, name| format!("{n} {name}{}", if n == 1 { "" } else { "s" });
        out += &format!(
            "Checked {} ({} listed): {}.\n",
            count(self.checked, "profile"),
            self.listed,
            count(self.errors.len(), "error")
        );
        out
    }
}

struct CheckedProfile<'a> {
    name: String,
    at: At<'a>,
    shells: Option<Vec<String>>,
    agents: Vec<String>,
}

pub fn check(
    path: &Path,
    tree: &Tree,
    prompts: impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Check> {
    // A hidden profile is checked as any other; only the count says how many
    // a person is offered.
    let profiles = tree.profiles()?;
    let listed: BTreeMap<_, _> = profiles
        .iter()
        .map(|(name, found)| (found.id.clone(), name.clone()))
        .collect();
    let shown = profiles
        .iter()
        .filter(|(_, found)| !read::hidden(tree, found.at))
        .count();

    // What is wrong in one place is said once, however many reach it.
    let mut errors = Vec::new();
    let mut reported = BTreeSet::new();
    let mut record = |error: Error| {
        if reported.insert(error.report(false)) {
            errors.push(error);
        }
    };

    // Each profile, a hidden one too, then every agent they reach, once, in
    // the order written.
    let mut visited: BTreeMap<String, CheckedProfile<'_>> = BTreeMap::new();
    let mut order = Vec::new();
    // A profile some profile names as an agent is read on the model that edge
    // gives it, so it is read from its writer. The rest are read first, each on
    // its own model. Any still unread after them is read last, on its own.
    let named: BTreeSet<String> = profiles
        .iter()
        .flat_map(|(_, found)| agents(tree, found.at))
        .filter_map(|agent| agent.ok().map(|found| found.id))
        .collect();
    let mut todo: Vec<(String, At<'_>, String, Option<String>)> = Vec::new();
    for (name, found) in profiles.iter().rev().filter(|(_, f)| named.contains(&f.id)) {
        todo.push((name.clone(), found.at, found.id.clone(), None));
    }
    for (name, found) in profiles
        .iter()
        .rev()
        .filter(|(_, f)| !named.contains(&f.id))
    {
        todo.push((name.clone(), found.at, found.id.clone(), None));
    }

    while let Some((name, at, id, edge)) = todo.pop() {
        if visited.contains_key(&id) {
            continue;
        }
        let shells = match read::inspect(path, tree, &name, at, &listed, edge.as_deref(), &prompts)
        {
            Ok(cfg) => Some(
                cfg.profile
                    .shells
                    .into_iter()
                    .map(|shell| shell.name)
                    .collect(),
            ),
            Err(error) => {
                record(error);
                None
            }
        };

        // The edges come from `read::entries`, which reads the profile strictly;
        // the walk stays on the tolerant `agents`, so a schema-broken profile
        // still reaches the agents it lists. A child whose edge cannot be read
        // is walked on its own model.
        let mut edges = BTreeMap::new();
        for entry in read::entries(tree, at, edge.as_deref(), &listed) {
            match entry {
                Ok((agent, edge)) => {
                    edges.insert(agent.found.id, edge);
                }
                Err(error) => record(error),
            }
        }
        let mut children = Vec::new();
        for agent in agents(tree, at).into_iter().rev() {
            match agent {
                Ok(found) => {
                    let child_name = listed.get(&found.id).unwrap_or(&found.id).clone();
                    let child_edge = edges.get(&found.id).cloned().flatten();

                    children.push(found.id.clone());
                    todo.push((child_name, found.at, found.id, child_edge));
                }
                Err(error) => record(error),
            }
        }

        order.push(id.clone());
        visited.insert(
            id,
            CheckedProfile {
                name,
                at,
                shells,
                agents: children,
            },
        );
    }

    check_policy_tools(tree, &order, &visited, &mut record);

    if let Some((_, first)) = profiles.first() {
        if let Err(error) = read::graph(tree, first, &listed, true) {
            record(error);
        }
    } else {
        record(Error::new("MissingProfile"));
    }

    if let Err(error) = crate::theme::theme(tree) {
        record(error);
    }
    if let Err(error) = crate::border::status(tree) {
        record(error);
    }
    if let Err(error) = crate::notify::notify(tree) {
        record(error);
    }
    if let Err(error) = crate::zoom::zoom(tree) {
        record(error);
    }
    let keys = match crate::keys::keys(tree) {
        Ok(keys) => keys,
        Err(error) => {
            record(error);
            BTreeMap::new()
        }
    };

    if tree.find("default")?.is_some()
        && let Err(error) = read::select(tree, None)
    {
        record(error);
    }

    check_root_keys(tree, &mut record);

    Ok(Check {
        errors,
        keys,
        checked: visited.len(),
        listed: shown,
    })
}

/// The root keys a person wrote: one lh reads, a file an include brings in,
/// or a namespace of entries, which a name in this file reaches or does not.
/// What is a mistake is a value where entries belong, and the name everybody
/// gets one letter wrong: a `profile:` for `profiles:` would otherwise quietly
/// turn every entry under it into nothing.
fn check_root_keys(tree: &Tree, record: &mut impl FnMut(Error)) {
    let names = schema::ROOT
        .iter()
        .map(|field| field.name)
        .collect::<Vec<_>>();
    let written = tree.written();

    for root in tree.roots() {
        if names.contains(&root.name) || root.include() {
            continue;
        }
        let Some(at) = root.at else {
            continue;
        };
        let namespace = matches!(&at.node.value, lh_yaml::Value::Map(_));
        let near = names
            .iter()
            .copied()
            .find(|name| distance(root.name, name) <= 1);
        let reason = match near {
            Some(one) if !reached(&written, root.name) => format!(
                "unknown root key `{}`; did you mean `{one}`? The root keys lh reads are {}",
                root.name,
                names.join(", ")
            ),
            _ if !namespace => format!(
                "unknown root key `{}`: a root key lh does not read holds entries, or a file \
                 as `{{include: PATH}}`; the root keys lh reads are {}",
                root.name,
                names.join(", ")
            ),
            _ => continue,
        };

        record(tree.fail(at, "InvalidKey", &reason));
    }
}

/// Whether a name written in the file reaches `name` or an entry of it.
fn reached(written: &[&str], name: &str) -> bool {
    (written.iter()).any(|written| {
        *written == name
            || written
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Whether `a` and `b` differ by one insertion, removal, substitution or two
/// letters swapped: the ways a name is mistyped.
fn distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut two = vec![0; b.len() + 1];
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0; b.len() + 1];
    for (i, left) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let substitute = previous[j] + usize::from(left != right);
            let mut least = substitute.min(previous[j + 1] + 1).min(current[j] + 1);
            if i > 0 && j > 0 && *left == b[j - 1] && a[i - 1] == *right {
                least = least.min(two[j - 1] + 1);
            }
            current[j + 1] = least;
        }
        std::mem::swap(&mut two, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }

    previous[b.len()]
}

/// Flags policy tool keys that match neither `"mcp"`, `"agent"`, nor any shell
/// declared on the profiles sharing that policy (or their reachable agent graphs).
fn check_policy_tools(
    tree: &Tree,
    order: &[String],
    visited: &BTreeMap<String, CheckedProfile<'_>>,
    record: &mut impl FnMut(Error),
) {
    struct PolicyKeyUse<'a> {
        at: At<'a>,
        tool: &'a str,
        profiles: Vec<&'a str>,
        shells: BTreeSet<&'a str>,
        complete: bool,
    }

    let mut groups: Vec<PolicyKeyUse<'_>> = Vec::new();
    let mut index_by_id: BTreeMap<(&Path, u32, u32), usize> = BTreeMap::new();

    for id in order {
        let Some(root) = visited.get(id) else {
            continue;
        };
        let Some(policy_at) = profile_field(tree, root.at, "policy") else {
            continue;
        };
        let Ok(policy_at) = schema::resolve(tree, policy_at) else {
            continue;
        };
        let Ok(members) = tree.members(policy_at) else {
            continue;
        };

        let reachable = reachable_shells(id, visited);

        for (key, _) in members {
            let tool = scalar(key).unwrap_or_default();
            if !lh_core::conversation::shell_named(tool) {
                continue;
            }

            let key_at = policy_at.inside(key);
            let identity = tree.source_key(key_at);
            let slot = match index_by_id.get(&identity).copied() {
                Some(slot) => slot,
                None => {
                    let slot = groups.len();
                    index_by_id.insert(identity, slot);
                    groups.push(PolicyKeyUse {
                        at: key_at,
                        tool,
                        profiles: Vec::new(),
                        shells: BTreeSet::new(),
                        complete: true,
                    });
                    slot
                }
            };

            let entry = &mut groups[slot];
            entry.profiles.push(&root.name);
            match &reachable {
                Some(shells) => entry.shells.extend(shells.iter().copied()),
                None => entry.complete = false,
            }
        }
    }

    for group in groups {
        if !group.complete || group.shells.contains(group.tool) {
            continue;
        }
        let available = Builtin::ALL
            .map(Builtin::name)
            .into_iter()
            .chain(group.shells.iter().copied())
            .collect::<Vec<_>>()
            .join(", ");
        let tool = group.tool;
        let reason = match group.profiles.as_slice() {
            [only] => format!(
                "policy tool `{tool}` on profile `{only}` matches no declared shell on this profile or its agents; available tools: {available}"
            ),
            _ => format!(
                "policy tool `{tool}` matches no declared shell on any profile using this policy or its agents; available tools: {available}"
            ),
        };

        record(tree.fail(group.at, "UnknownTool", &reason).field("policy"));
    }
}

/// Every shell name declared on `id` or any agent it reaches. Returns `None`
/// if any reachable profile failed to resolve so broken children do not cause
/// spurious dead-key errors on parents.
fn reachable_shells<'a>(
    id: &'a str,
    visited: &'a BTreeMap<String, CheckedProfile<'_>>,
) -> Option<BTreeSet<&'a str>> {
    let mut shells = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![id];

    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            continue;
        }
        let info = visited.get(current)?;
        let own = info.shells.as_deref()?;
        shells.extend(own.iter().map(String::as_str));

        for child in &info.agents {
            stack.push(child.as_str());
        }
    }

    Some(shells)
}

/// Reads a single field from a profile mapping without rejecting unrelated
/// unknown sibling keys already reported by `read::inspect`.
fn profile_field<'a>(tree: &'a Tree, at: At<'a>, name: &str) -> Option<At<'a>> {
    let profile_at = schema::resolve(tree, at).ok()?;
    let members = tree.members(profile_at).ok()?;

    members
        .into_iter()
        .find(|(key, _)| scalar(key) == Some(name))
        .map(|(_, value)| value)
}

/// The profiles the one at `at` names as its agents, as written, even when the
/// profile has unrelated schema errors.
fn agents<'a>(tree: &'a Tree, at: At<'a>) -> Vec<Result<Found<'a>>> {
    let Some(agents) = profile_field(tree, at, "agents") else {
        return Vec::new();
    };

    let agents = match tree.input(agents) {
        Ok(agents) => agents,
        Err(error) => return vec![Err(error)],
    };
    let lh_yaml::Value::List(items) = &agents.node.value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|node| agent_profile(tree, agents.inside(node)).map(|at| tree.profile(at)))
        .collect()
}

/// What an `agents` entry names: the entry itself, or the profile a
/// `{profile, name}` record selects. A record that names no profile says
/// nothing here: `read::inspect` says so once, as its own field.
fn agent_profile<'a>(tree: &'a Tree, at: At<'a>) -> Option<At<'a>> {
    match scalar(at.node) {
        Some(_) => Some(at),
        None => profile_field(tree, at, "profile"),
    }
}
