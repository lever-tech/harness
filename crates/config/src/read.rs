//! Resolve schema records into the consumer-facing settings; no host I/O.
use crate::{
    layer::{
        McpEntry, McpServer, McpTransport, McpWire, MeterSpec, Mount, ServerName, ShellSpec,
        ToolDescriptions, ToolPattern,
    },
    prompts::Prompts,
    schema::{self, Record},
    settings::{
        COMPACT_RESERVE_DEFAULT, Config, MAX_RUNNING_AGENTS_DEFAULT, Profile,
        RETRY_BUDGET_S_DEFAULT, RETRY_BUDGET_S_LIMIT,
    },
    tree::{At, Found, Tree, scalar},
};
use lh_core::{
    argv::{self, Argv, InputMode},
    error::{Error, Fact, Result},
    json::Int,
    limits::{self, Form, Scale},
    model::{Dialect, Effort, Wire},
    policy::Policy,
    usage::{Billing, Billings},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// A profile's record. `compact_threshold` moved to the model, and a file
/// that still writes it here is told where it went, not that it is unknown.
pub(crate) fn profile<'a>(tree: &'a Tree, at: At<'a>) -> Result<Record<'a>> {
    let at = schema::resolve(tree, at)?;
    if let Ok(members) = tree.members(at)
        && let Some((_, moved)) = members
            .into_iter()
            .find(|(key, _)| scalar(key) == Some("compact_threshold"))
    {
        let reason = "how full the window may be before compaction is the model's: \
                      write `compact_threshold` under `model`";

        return Err(tree
            .fail(moved, "InvalidConfig", reason)
            .field("compact_threshold"));
    }

    Record::read(tree, at, schema::PROFILE)
}

/// Whether a profile asks to stay out of the listing. A record that does
/// not read as one is not hidden here: `check` says what is wrong with it.
pub(crate) fn hidden(tree: &Tree, at: At<'_>) -> bool {
    let Ok(profile) = profile(tree, at) else {
        return false;
    };
    let hidden = profile.typed::<bool>("hidden");

    hidden.ok().flatten().unwrap_or(false)
}

/// Every profile a person is offered: those that do not say `hidden: true`.
pub(crate) fn listed(tree: &Tree) -> Result<Vec<(String, Found<'_>)>> {
    let mut listed = Vec::new();

    for (name, found) in tree.profiles()? {
        if !hidden(tree, found.at) {
            listed.push((name, found));
        }
    }

    Ok(listed)
}

pub(crate) fn select<'a>(tree: &'a Tree, requested: Option<&str>) -> Result<(String, Found<'a>)> {
    let profiles = tree.profiles()?;
    let default = default_name(tree, "profile")?;
    let name = requested.or(default.as_deref());
    if let Some(name) = name {
        if let Some((name, found)) = profiles.iter().find(|(short, _)| short == name) {
            return Ok((
                name.clone(),
                Found {
                    at: found.at,
                    id: found.id.clone(),
                },
            ));
        }
        if let Some(found) = tree.find(name)? {
            let name = profiles
                .iter()
                .find(|(_, other)| other.id == found.id)
                .map_or_else(|| name.to_owned(), |(name, _)| name.clone());
            return Ok((name, found));
        }
    }
    // Only a profile the file lists is taken when none is named.
    let offered: Vec<_> = profiles
        .iter()
        .filter(|(_, found)| !hidden(tree, found.at))
        .collect();
    if name.is_none() && offered.len() == 1 {
        let (name, found) = offered[0];

        return Ok((
            name.clone(),
            Found {
                at: found.at,
                id: found.id.clone(),
            },
        ));
    }
    let names = offered
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let error = Error::new(if name.is_some() {
        "UnknownProfile"
    } else {
        "MissingProfile"
    });
    Err(error.with(Fact::Detail("profiles", names)))
}

/// What `default` says, by key: `default: NAME` names the profile alone, and
/// `default: {profile, model}` names both.
pub(crate) fn default_name(tree: &Tree, key: &'static str) -> Result<Option<String>> {
    let Some(found) = tree.find("default")? else {
        return Ok(None);
    };
    let at = tree.input(found.at)?;
    let record = match scalar(at.node) {
        Some(_) if key == "profile" => return Ok(scalar(at.node).map(str::to_owned)),
        Some(_) => return Ok(None),
        None => Record::read(tree, at, schema::DEFAULT)?,
    };

    record.typed::<String>(key)
}

/// The model a profile runs on: `model` names one for this run, else its
/// own, else the one `default` names.
pub(crate) fn model_record<'a>(
    tree: &'a Tree,
    p: &Record<'a>,
    model: Option<&str>,
) -> Result<Record<'a>> {
    let at = match model {
        Some(name) => named(tree, p, name)?,
        None => match p.get("model") {
            Some(at) => at,
            None => {
                let name = default_name(tree, "model")?.ok_or_else(|| {
                    p.tree.fail(
                        p.at,
                        "InvalidConfig",
                        "this profile names no model, and `default` names none either: \
                         give `model:` here, or `default: {profile: NAME, model: MODEL}`",
                    )
                })?;
                // `default` is the root file's: its name is looked up there,
                // as `--model` looks one up, whichever file the profile is in.
                named(tree, p, &name)?
            }
        },
    };

    Record::read(tree, at, schema::MODEL).map_err(model_name)
}

/// The canonical id of the model `at` names as written, through any input it
/// was given. `None` when it reaches no model's own path (`models/x`,
/// `crew/models/x`): an input bound to a record written in place names none.
fn named_id(tree: &Tree, at: At<'_>) -> Result<Option<String>> {
    let id = tree.name(at)?.id;
    Ok(id.split('/').any(|part| part == "models").then_some(id))
}

/// The model `name` of the file, as `--model` names one: the whole name it
/// is written as there, or its key under the file's `models`. A name the
/// file does not offer is refused with the ones it does.
fn named<'a>(tree: &'a Tree, p: &Record<'a>, name: &str) -> Result<At<'a>> {
    let found = match tree.find(&format!("models/{name}"))? {
        Some(found) => Some(found),
        None => tree.find(name)?,
    };
    if let Some(found) = found {
        return Ok(found.at);
    }

    Err(unknown_model(tree, p.at, name)?)
}

/// The refusal of a model `name` the file does not offer, at `at`, with the
/// ones it does.
fn unknown_model(tree: &Tree, at: At<'_>, name: &str) -> Result<Error> {
    let models = model_names(tree)?;
    let reason = match models.is_empty() {
        true => "this file holds no `models` to name: give the model its record, \
                 or `default: {profile: NAME, model: MODEL}`"
            .to_owned(),
        false => format!(
            "`{name}` names no model of this file: give one of `models`, \
             as `{name}` or `models/{name}`"
        ),
    };

    Ok(tree
        .fail(at, "UnknownModel", &reason)
        .with(Fact::Detail("models", models.join(", ")))
        .field("model"))
}

/// The id of the model an `agents` entry names, read where the entry writes
/// it: `models/NAME` or `NAME` of that file, so a crew's entry names the crew's.
fn entry_model(tree: &Tree, at: At<'_>) -> Result<String> {
    // The name as written, before any input is followed: an input the crew
    // was given is still a name, and the binding resolves it to its id.
    let Some(name) = scalar(at.node) else {
        let reason = "an agent's model is named by its key, not written inline";
        return Err(tree.fail(at, "InvalidConfig", reason).field("model"));
    };
    let found = match tree.find_from(at, &format!("models/{name}"))? {
        Some(found) => Some(found),
        None => tree.find_from(at, name)?,
    };
    match found {
        Some(found) => Ok(found.id),
        None => Err(unknown_model(tree, at, name)?),
    }
}

/// The id of the model `name` names in the root, as `named` finds it; a name
/// the root does not hold is kept as written, for `named` to refuse.
pub(crate) fn root_id(tree: &Tree, name: &str) -> Result<String> {
    let found = match tree.find(&format!("models/{name}"))? {
        Some(found) => Some(found),
        None => tree.find(name)?,
    };

    Ok(found.map_or_else(|| name.to_owned(), |found| found.id))
}

/// The model a profile runs on, as its file says it. A child can be given a
/// name and takes it through its entry. An inline record cannot be named, so
/// a child of an inline model does not take it: see `runs_on`.
enum Model {
    Named(String),
    Inline,
}

/// The model a profile runs on: `passed` names one for this run, else its own
/// `model`, else the one `default` names. `None` when it has none at all.
fn effective(tree: &Tree, p: &Record<'_>, passed: Option<&str>) -> Result<Option<Model>> {
    if let Some(name) = passed {
        return Ok(Some(Model::Named(root_id(tree, name)?)));
    }
    if let Some(at) = p.get("model") {
        // Classified as written: a name stays a name through an input, and
        // resolves to the canonical id of the model it reaches. A record
        // written in place, or an input bound to one, names no model.
        let model = match scalar(at.node) {
            Some(_) => match named_id(tree, at)? {
                Some(id) => Model::Named(id),
                None => Model::Inline,
            },
            None => Model::Inline,
        };
        return Ok(Some(model));
    }
    let Some(name) = default_name(tree, "model")? else {
        return Ok(None);
    };

    Ok(Some(Model::Named(root_id(tree, &name)?)))
}

/// The model an `agents` entry runs on, where that is not the child's own
/// resolution: the entry's `model`; else, for a child with no `model` of its
/// own, the model its writer runs on. `None` leaves the child its own.
///
/// The one exception: an inline writer model has no name to pass down, so a
/// child with no `model` of its own gets none here. It resolves on its own:
/// `default` if that names one, else the usual "names no model" error.
fn runs_on(child: &Record<'_>, agent: &Agent<'_>, writer: Option<&Model>) -> Option<String> {
    if let Some(model) = &agent.model {
        return Some(model.clone());
    }
    if child.get("model").is_some() {
        return None;
    }
    match writer {
        Some(Model::Named(name)) => Some(name.clone()),
        None | Some(Model::Inline) => None,
    }
}

/// Each `agents` entry of the profile at `at`, with the model it runs on where
/// that is not its own resolution, given the model the profile runs on.
pub(crate) fn entries<'a>(
    tree: &'a Tree,
    at: At<'a>,
    model: Option<&str>,
    listed: &BTreeMap<String, String>,
) -> Vec<Result<(Agent<'a>, Option<String>)>> {
    let p = match profile(tree, at) {
        Ok(p) => p,
        Err(error) => return vec![Err(error)],
    };
    let Some(list) = p.get("agents") else {
        return Vec::new();
    };
    let items = match named_items(tree, list, "agents") {
        Ok(items) => items,
        Err(error) => return vec![Err(error)],
    };
    let writer = match effective(tree, &p, model) {
        Ok(writer) => writer,
        Err(error) => return vec![Err(error)],
    };

    items
        .into_iter()
        .map(|at| -> Result<_> {
            let agent = agent(tree, at, listed)?;
            let child = profile(tree, agent.found.at)?;
            let edge = runs_on(&child, &agent, writer.as_ref());

            Ok((agent, edge))
        })
        .collect()
}

/// The model each `agents` entry of the profile at `at` names itself, by
/// visible name: the models written, not the ones inherited.
pub(crate) fn entry_models<'a>(
    tree: &'a Tree,
    at: At<'a>,
    listed: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let p = profile(tree, at)?;
    let mut models = BTreeMap::new();
    if let Some(list) = p.get("agents") {
        for at in named_items(tree, list, "agents")? {
            let agent = agent(tree, at, listed)?;
            if let Some(model) = agent.model {
                models.insert(agent.visible, model);
            }
        }
    }

    Ok(models)
}

/// The efforts each `agents` entry of the profile at `at` prefers, by
/// visible name: the ones written, not the ones inherited.
pub(crate) fn entry_efforts<'a>(
    tree: &'a Tree,
    at: At<'a>,
    listed: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, Vec<Effort>>> {
    let p = profile(tree, at)?;
    let mut efforts = BTreeMap::new();
    if let Some(list) = p.get("agents") {
        for at in named_items(tree, list, "agents")? {
            let agent = agent(tree, at, listed)?;
            if !agent.effort.is_empty() {
                efforts.insert(agent.visible, agent.effort);
            }
        }
    }

    Ok(efforts)
}

/// How this model's provider charges: the model's own word, else its
/// provider's, else the default, which is by the token.
fn billing(model: &Record<'_>, provider: &Record<'_>) -> Result<Billing> {
    let own: Option<Billing> = model.typed("billing")?;
    let inherited: Option<Billing> = provider.typed("billing")?;

    Ok(own.or(inherited).unwrap_or_default())
}

/// How every provider and model a file holds bills, keyed by the endpoint and
/// the model id a session log keeps of them: `lh stats` reads the logs it
/// already has, so it can only ask the file what those names mean now.
pub(crate) fn billings(tree: &Tree) -> Result<Billings> {
    let mut billings = Billings::default();

    if let Some(found) = tree.find("providers")? {
        for (_, at) in tree.members(tree.input(found.at)?)? {
            let provider = Record::read(tree, at, schema::PROVIDER)?;

            add_endpoint(tree, &mut billings, &provider)?;
        }
    }
    if let Some(found) = tree.find("models")? {
        for (_, at) in tree.members(tree.input(found.at)?)? {
            add_model(tree, &mut billings, &Record::read(tree, at, schema::MODEL)?)?;
        }
    }
    // A profile may write its model and its provider in place rather than
    // name them, and the daemon honours that record as it is: the log then
    // holds an endpoint and a model id that are in no `models` map at all.
    for (_, found) in tree.profiles()? {
        let profile = Record::read(tree, found.at, schema::PROFILE)?;

        if profile.get("model").is_none() {
            continue;
        }
        add_model(tree, &mut billings, &model_record(tree, &profile, None)?)?;
    }

    Ok(billings)
}

/// What a provider record says of itself: the endpoint and, unless a model
/// says otherwise, every model served there.
fn add_endpoint(tree: &Tree, billings: &mut Billings, provider: &Record<'_>) -> Result<()> {
    let endpoint: String = tree.typed(provider.need("endpoint")?)?;
    let own: Option<Billing> = provider.typed("billing")?;

    billings.endpoint(&endpoint, own.unwrap_or_default());

    Ok(())
}

/// What one model record says of itself, under the endpoint it is served at.
fn add_model(tree: &Tree, billings: &mut Billings, model: &Record<'_>) -> Result<()> {
    let provider = Record::read(tree, model.need("provider")?, schema::PROVIDER)?;
    let endpoint: String = tree.typed(provider.need("endpoint")?)?;
    let id: String = tree.typed(model.need("id")?)?;

    billings.model(&endpoint, &id, billing(model, &provider)?);

    Ok(())
}

/// The models the file's root `models` map offers, in written order.
pub(crate) fn model_names(tree: &Tree) -> Result<Vec<String>> {
    let Some(found) = tree.find("models")? else {
        return Ok(Vec::new());
    };
    let at = tree.input(found.at)?;
    let names = tree
        .members(at)?
        .into_iter()
        .filter_map(|(key, _)| scalar(key).map(str::to_owned))
        .collect();

    Ok(names)
}

/// The efforts a role prefers, in order: a list, or the one a scalar names.
fn preferences(tree: &Tree, p: &Record<'_>) -> Result<Vec<Effort>> {
    let Some(at) = p.get("effort") else {
        return Ok(Vec::new());
    };
    let at = tree.input(at)?;
    let efforts = match &at.node.value {
        lh_yaml::Value::List(_) => tree.typed::<Vec<Effort>>(at),
        _ => tree.typed::<Effort>(at).map(|effort| vec![effort]),
    }
    .map_err(|error| error.field("effort"))?;
    if efforts
        .iter()
        .enumerate()
        .any(|(i, effort)| efforts[..i].contains(effort))
    {
        return Err(tree
            .fail(
                at,
                "InvalidConfig",
                "an effort is named once: drop the repeat",
            )
            .field("effort"));
    }

    Ok(efforts)
}

/// Record names must be resolved before input substitution erases the name
/// of an absent server or a supplied profile record. A value that is not a
/// list names the field it was written under.
fn named_items<'a>(tree: &'a Tree, at: At<'a>, field: &'static str) -> Result<Vec<At<'a>>> {
    let at = tree.input(at)?;
    let lh_yaml::Value::List(items) = &at.node.value else {
        return Err(tree.fail(at, "InvalidConfig", "a list").field(field));
    };
    Ok(items.iter().map(|node| at.inside(node)).collect())
}

/// One `agents` entry: the profile it names, and the name the writing profile
/// starts it under. A plain entry shows the profile's own listed name; a
/// `{profile, name}` record shadows it for that profile alone, as a shell
/// selection shadows a shell.
pub(crate) struct Agent<'a> {
    /// The name the writing profile's model is told and answers by.
    pub(crate) visible: String,
    /// The profile that runs: what the entry names, as the file lists it.
    pub(crate) target: String,
    pub(crate) found: Found<'a>,
    /// Where the entry is written.
    pub(crate) at: At<'a>,
    /// The model the entry names, as its canonical id, if it names one.
    pub(crate) model: Option<String>,
    /// The efforts the entry prefers, in order; empty when it names none.
    pub(crate) effort: Vec<Effort>,
}

fn agent<'a>(tree: &'a Tree, at: At<'a>, listed: &BTreeMap<String, String>) -> Result<Agent<'a>> {
    let selection = match scalar(at.node) {
        Some(_) => None,
        None => Some(Record::read(tree, at, schema::AGENT_SELECTION)?),
    };
    let named = match &selection {
        Some(selection) => selection.need("profile")?,
        None => at,
    };
    let found = tree.profile(named)?;
    let target = listed
        .get(&found.id)
        .cloned()
        .unwrap_or_else(|| found.id.clone());
    let written = match &selection {
        Some(selection) => selection.typed::<String>("name")?,
        None => None,
    };
    let visible = match written {
        Some(name) if lh_core::conversation::server_named(&name) => name,
        Some(_) => {
            let reason = "an agent's visible name is 1 to 64 of A-Z a-z 0-9 _ -";
            return Err(tree.fail(at, "InvalidAgentName", reason).field("agents"));
        }
        None => target.clone(),
    };

    let model = match &selection {
        Some(selection) => selection
            .get("model")
            .map(|at| entry_model(tree, at))
            .transpose()?,
        None => None,
    };
    let effort = match &selection {
        Some(selection) => preferences(tree, selection)?,
        None => Vec::new(),
    };

    Ok(Agent {
        at,
        model,
        effort,
        visible,
        target,
        found,
    })
}

/// Every profile the file lists, a hidden one too, plus their reachable
/// entries. Names resolve at each edge, never relative to the selected
/// profile. The DFS stays on the heap.
pub(crate) fn graph<'a>(
    tree: &'a Tree,
    selected: &Found<'a>,
    listed: &BTreeMap<String, String>,
    all: bool,
) -> Result<BTreeMap<String, Found<'a>>> {
    let mut todo = Vec::new();
    if all {
        todo.extend(tree.profiles()?.into_iter().map(|(_, found)| found));
    }
    todo.push(Found {
        at: selected.at,
        id: selected.id.clone(),
    });
    let mut nodes = BTreeMap::new();
    let mut edges = BTreeMap::new();
    while let Some(found) = todo.pop() {
        if nodes.contains_key(&found.id) {
            continue;
        }
        let profile = profile(tree, found.at)?;
        let mut children = Vec::new();
        if let Some(at) = profile.get("agents") {
            for at in named_items(tree, at, "agents")? {
                let child = agent(tree, at, listed)?.found;
                children.push(child.id.clone());
                todo.push(child);
            }
        }
        edges.insert(found.id.clone(), children);
        nodes.insert(found.id.clone(), found);
    }
    let mut active = BTreeMap::new();
    let mut done = BTreeSet::new();
    let mut stack: Vec<(&str, usize)> = Vec::new();
    for id in nodes.keys() {
        if done.contains(id.as_str()) {
            continue;
        }
        stack.push((id, 0));
        active.insert(id.as_str(), 0);
        while let Some((id, next)) = stack.last_mut() {
            let Some(child) = edges[*id].get(*next) else {
                done.insert(*id);
                active.remove(id);
                stack.pop();
                continue;
            };
            *next += 1;
            if let Some(index) = active.get(child.as_str()) {
                let cycle = stack[*index..]
                    .iter()
                    .map(|(id, _)| *id)
                    .chain([child.as_str()]);
                let reason = cycle.collect::<Vec<_>>().join(" -> ");
                return Err(tree.fail(nodes[child].at, "AgentCycle", &reason));
            }
            if !done.contains(child.as_str()) {
                active.insert(child.as_str(), stack.len());
                stack.push((child, 0));
            }
        }
    }
    Ok(nodes)
}

pub(crate) fn parse(
    path: &Path,
    tree: &Tree,
    requested: Option<&str>,
    model: Option<&str>,
    mut prompts: impl FnMut(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let (name, selected) = select(tree, requested)?;
    let names = Config::names(tree)?;
    let listed: BTreeMap<_, _> = tree
        .profiles()?
        .into_iter()
        .map(|(name, found)| (found.id, name))
        .collect();
    // Walked for its cycle check alone: a cycle is refused here.
    graph(tree, &selected, &listed, false)?;
    // Each profile is read on the model its edge gives it: the run's model for
    // the selected profile; for an agent, its entry's, else none (its own).
    let mut todo = vec![(selected, model.map(str::to_owned))];
    let mut read = BTreeSet::new();
    let mut result = None;
    while let Some((found, incoming)) = todo.pop() {
        if !read.insert(found.id.clone()) {
            continue;
        }
        let profile = profile(tree, found.at)?;
        for child in entries(tree, found.at, incoming.as_deref(), &listed) {
            let (agent, edge) = child?;
            todo.push((agent.found, edge));
        }
        let mut cfg = resolved(
            path,
            tree,
            &name,
            &profile,
            &listed,
            incoming.as_deref(),
            &mut prompts,
        )?;
        if result.is_none() {
            cfg.profiles = names.clone();
            result = Some(cfg);
        }
    }
    Ok(result.expect("selected profile"))
}

pub(crate) fn inspect(
    path: &Path,
    tree: &Tree,
    name: &str,
    at: At<'_>,
    listed: &BTreeMap<String, String>,
    model: Option<&str>,
    prompts: &impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let profile = profile(tree, at)?;
    let mut prompts = |file: &Profile| prompts(file);
    resolved(path, tree, name, &profile, listed, model, &mut prompts)
}

fn profile_description(p: &Record<'_>) -> Result<Option<String>> {
    let Some(at) = p.get("description") else {
        return Ok(None);
    };
    let at = p.tree.input(at)?;
    crate::prompts::parse_description(&at.node.value)
        .map(Some)
        .ok_or_else(|| {
            p.tree.fail(
                at,
                "InvalidConfig",
                "a profile's description is 1 to 1024 characters on one line without control or bidi characters",
            )
        })
}

fn model_name(error: Error) -> Error {
    if error.name() == "UnknownName" {
        error.with(Fact::Reason("a model's id belongs under `id`".into()))
    } else {
        error
    }
}

fn resolved(
    path: &Path,
    tree: &Tree,
    name: &str,
    p: &Record<'_>,
    listed: &BTreeMap<String, String>,
    model: Option<&str>,
    prompts: &mut impl FnMut(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let m = model_record(tree, p, model)?;
    // The canonical id of the model this load runs on, whichever way it was
    // named: a passed name, the profile's own, or the default's.
    let effective_model = effective(tree, p, model)?;
    let model_id = match &effective_model {
        Some(Model::Named(id)) => Some(id.clone()),
        Some(Model::Inline) | None => None,
    };
    let model_name = match &effective_model {
        Some(Model::Named(id)) => id.rsplit('/').next().map(str::to_owned),
        Some(Model::Inline) | None => None,
    };
    let provider = Record::read(tree, m.need("provider")?, schema::PROVIDER)?;
    let context_tokens: Option<Int<1, 1_000_000_000>> = m.typed("context_tokens")?;
    let compact_reserve: Int<1, 1_000_000_000> = p
        .typed("compact_reserve")?
        .unwrap_or(Int::of::<COMPACT_RESERVE_DEFAULT>());
    let room = context_tokens
        .map(|window| Int::nearest(window.get().saturating_sub(compact_reserve.get())));
    if let Some(at) = p.get("compact_threshold") {
        let reason = "how full the window may be before compaction is the model's: \
                      write `compact_threshold` under `model`";
        return Err(tree
            .fail(at, "InvalidConfig", reason)
            .field("compact_threshold"));
    }
    let children = entries(tree, p.at, model, listed);
    let model: String = tree.typed(m.need("id")?)?;
    let mut paths = Paths::default();
    let limits = limits(&provider, &mut paths)?;
    let shells = shells(p, &mut paths)?;
    let selected = servers(p, &mut paths)?;
    let description = profile_description(p)?;
    let mut agents = Vec::new();
    let mut agent_targets = BTreeMap::new();
    let mut agent_descriptions = BTreeMap::new();
    let mut agent_models = BTreeMap::new();
    let mut agent_efforts = BTreeMap::new();
    let mut shown = BTreeSet::new();
    for entry in children {
        let (child, edge) = entry?;
        if !shown.insert(child.visible.clone()) {
            let reason = "duplicate visible agent name";
            return Err(tree.fail(child.at, "InvalidConfig", reason).field("agents"));
        }
        let child_record = profile(tree, child.found.at)?;
        if let Some(desc) = profile_description(&child_record)? {
            agent_descriptions.insert(child.visible.clone(), desc);
        }
        if child.visible != child.target {
            agent_targets.insert(child.visible.clone(), child.target.clone());
        }
        // An edge is the model the child must run on instead of its own: its
        // entry's, or its writer's when it names none of its own. Without one,
        // the child keeps the model its own profile names, so it is not listed.
        if let Some(model) = edge {
            agent_models.insert(child.visible.clone(), model);
        }
        if !child.effort.is_empty() {
            agent_efforts.insert(child.visible.clone(), child.effort);
        }
        agents.push(child.visible);
    }
    let endpoint: String = tree.typed(provider.need("endpoint")?)?;
    let wire: Wire = provider.typed("wire")?.unwrap_or_default();
    let dialect: Dialect = provider
        .typed("dialect")?
        .unwrap_or_else(|| Dialect::detect(wire, &endpoint));
    // The role's preference first, then the model's own: a preference that
    // this model offers nothing of leaves the model's standing.
    let offered = m
        .typed::<Vec<Effort>>("efforts")?
        .unwrap_or_else(|| wire.efforts().to_vec());
    // A role's preference is total: an effort this model does not offer is
    // simply not the one it takes. A model's own default is not: it says
    // what the model is, so the wire must take it.
    let own = m.typed::<Effort>("default_effort")?;
    if let Some(effort) = own
        && !offered.contains(&effort)
    {
        let reason = "the default effort must be one the model offers";
        return Err(m
            .locate(tree.fail(m.need("default_effort")?, "InvalidEffort", reason))
            .field("default_effort"));
    }
    let preferred = preferences(tree, p)?
        .into_iter()
        .find(|effort| offered.contains(effort));
    let effort = preferred.or(own);
    let profile = Profile {
        endpoint,
        configured_model: model.clone(),
        id: model,
        wire,
        dialect,
        api_key_command: provider.typed("api_key_command")?,
        headers: provider.typed("headers")?.unwrap_or_default(),
        context_tokens,
        max_tokens: m.typed("max_tokens")?,
        cost: m.typed("cost")?,
        billing: billing(&m, &provider)?,
        media: m.typed("media")?.unwrap_or_default(),
        cache_ttl: m.typed("cache_ttl")?,
        extra_body: m.typed("extra_body")?,
        efforts: m.typed("efforts")?,
        effort,
        compact_threshold: m.typed("compact_threshold")?.or(room),
        compact_reserve,
        compaction: p.typed("compaction")?.unwrap_or_default(),
        max_running_agents: p
            .typed("max_running_agents")?
            .unwrap_or(Int::of::<MAX_RUNNING_AGENTS_DEFAULT>()),
        tool_descriptions: tools(p, &mut paths)?,
        shells,
        meter: meter(p, &mut paths)?,
        hidden: p.typed("hidden")?.unwrap_or(false),
        description,
        mcp: selected.entries,
        agents,
        agent_targets,
        agent_descriptions,
        agent_models,
        agent_efforts,
        rules: paths.list(p, "rules")?,
        compact: paths.list(p, "compact")?,
        mounts: mounts(p, &mut paths)?,
        policy: policy(p, &mut paths)?,
        limits,
        ca_file: paths.optional(&provider, "ca_file")?,
        allow_http: provider.typed("allow_http")?.unwrap_or(false),
        proxy_env: provider.typed("proxy_env")?.unwrap_or(false),
        retry_budget_s: p
            .typed("retry_budget_s")?
            .unwrap_or(Int::of::<RETRY_BUDGET_S_DEFAULT>()),
        mcp_servers: selected.definitions,
        absent_servers: selected.absent,
        confined: paths.confined,
    };
    profile
        .compaction
        .check()
        .map_err(|error| p.locate(error.field("compaction")))?;
    let prompts = prompts(&profile).map_err(|error| p.locate(error))?;
    prompts.check().map_err(|error| p.locate(error))?;
    let cfg = Config {
        name: name.into(),
        profiles: Vec::new(),
        profile,
        prompts,
        effort: None,
        path: path.to_owned(),
        auto: false,
        model_id,
        model_name,
    };
    cfg.validate().map_err(|error| {
        if provider.wrote(&error) {
            provider.locate(error)
        } else if m.wrote(&error) {
            m.locate(error)
        } else {
            p.locate(error)
        }
    })?;
    Ok(cfg)
}

/// Authentication reads the same host fields, but no prompts or model validation.
pub(crate) fn authentication(
    tree: &Tree,
    confined: impl FnOnce(&[(PathBuf, PathBuf)]) -> Result<()>,
) -> Result<(Option<PathBuf>, bool)> {
    let (_, selected) = select(tree, None)?;
    let p = profile(tree, selected.at)?;
    let model = model_record(tree, &p, None)?;
    let _: String = tree.typed(model.need("id")?)?;
    let provider = Record::read(tree, model.need("provider")?, schema::PROVIDER)?;
    let _: String = tree.typed(provider.need("endpoint")?)?;
    let mut paths = Paths::default();
    servers(&p, &mut paths)?;
    paths.list(&p, "rules")?;
    paths.list(&p, "compact")?;
    shells(&p, &mut paths)?;
    tools(&p, &mut paths)?;
    mounts(&p, &mut paths)?;
    policy(&p, &mut paths)?;
    let ca = paths.optional(&provider, "ca_file")?;
    let _: Option<bool> = provider.typed("allow_http")?;
    let proxy = provider.typed("proxy_env")?.unwrap_or(false);
    let _: Option<Int<0, RETRY_BUDGET_S_LIMIT>> = p.typed("retry_budget_s")?;
    confined(&paths.confined)?;
    Ok((ca, proxy))
}

/// The profile's shells in the order written, each with what its commands
/// run through and where. A profile that does not say has the one of every
/// default; one that says `[]` has none.
fn shells(p: &Record<'_>, paths: &mut Paths) -> Result<Vec<ShellSpec>> {
    let Some(at) = p.get("shells") else {
        return Ok(vec![ShellSpec::default_shell()]);
    };
    let mut shells = Vec::new();
    let mut names = BTreeSet::new();

    for at in named_items(p.tree, at, "shells")? {
        let selection = match scalar(at.node) {
            Some(_) => None,
            None => Some(Record::read(p.tree, at, schema::SHELL_SELECTION)?),
        };
        let shell = match &selection {
            Some(selection) => selection.need("shell")?,
            None => at,
        };
        let name = match &selection {
            Some(selection) => selection.typed::<String>("name")?,
            None => None,
        };
        let target = match &selection {
            Some(selection) => target(p.tree, selection)?,
            None => None,
        };
        let found = match scalar(shell.node) {
            Some(_) => Some(p.tree.name(shell)?),
            None => None,
        };
        let name = name
            .or_else(|| {
                found
                    .as_ref()
                    .map(|found| found.id.rsplit('/').next().unwrap_or("").into())
            })
            .ok_or_else(|| {
                p.tree
                    .fail(at, "InvalidConfig", "an inline shell requires name")
            })?;

        if !lh_core::conversation::shell_named(&name) {
            let reason = "a shell's name is 1 to 64 of A-Z a-z 0-9 _ -, and not mcp or agent";
            return Err(p.tree.fail(at, "InvalidShellName", reason).field("shells"));
        }
        if !names.insert(name.clone()) {
            let reason = "duplicate visible shell name";
            return Err(p.tree.fail(at, "InvalidConfig", reason).field("shells"));
        }

        let record = Record::read(
            p.tree,
            found.as_ref().map_or(shell, |found| found.at),
            schema::SHELL,
        )?;
        let command = launcher(p.tree, &record, paths)?;
        let cwd_takes = "a shell's cwd is a path or `$target`";
        let target_takes = "a shell's target is text or `$PWD`";
        let cwd = text(p.tree, &record, "cwd", cwd_takes, true)?;
        let target = match target {
            Some(target) => Some(target),
            None => text(p.tree, &record, "target", target_takes, false)?,
        };
        let env = env(p.tree, &record)?;
        let description = paths.optional(&record, "description")?;
        let timeout_s = record
            .typed::<Int<0, { lh_core::conversation::TIMEOUT_LIMIT }>>("timeout_s")?
            .unwrap_or(Int::of::<{ argv::SHELL_TIMEOUT_S }>());
        let max_timeout_s = record
            .typed::<Int<0, { lh_core::conversation::TIMEOUT_LIMIT }>>("max_timeout_s")?
            .unwrap_or(Int::of::<{ lh_core::conversation::TIMEOUT_LIMIT }>());
        if max_timeout_s.get() > 0
            && (timeout_s.get() == 0 || timeout_s.get() > max_timeout_s.get())
        {
            let reason = format!(
                "timeout_s must be 1 to {} when max_timeout_s is {}",
                max_timeout_s.get(),
                max_timeout_s.get()
            );
            let where_at = record
                .need("timeout_s")
                .or_else(|_| record.need("max_timeout_s"))
                .unwrap_or(at);
            return Err(p
                .tree
                .fail(where_at, "InvalidConfig", &reason)
                .field("timeout_s"));
        }
        let output_bytes = record
            .typed::<Int<1024, 1_048_576>>("output_bytes")?
            .unwrap_or(Int::of::<{ argv::SHELL_OUTPUT_BYTES }>());
        let input = record.typed("input")?.unwrap_or(InputMode::Arg);
        stdin_command(p.tree, &record, &command, input)?;

        shells.push(ShellSpec {
            name,
            command,
            cwd,
            target,
            input,
            env,
            description,
            timeout_s,
            max_timeout_s,
            output_bytes,
        });
    }

    if shells.len() > argv::SHELL_LIMIT {
        let reason = format!("a profile has at most {} shells", argv::SHELL_LIMIT);
        return Err(p.tree.fail(at, "InvalidConfig", &reason).field("shells"));
    }

    Ok(shells)
}

/// A selection's `target`, when it writes one: it overrides the record's.
fn target(tree: &Tree, selection: &Record<'_>) -> Result<Option<String>> {
    let Some(target) = selection.typed::<String>("target")? else {
        return Ok(None);
    };
    let takes = "a shell's target is text or `$PWD`";
    shell_text(tree, selection.need("target")?, &target, takes, false)?;

    Ok(Some(target))
}

/// What a shell's commands run through: its `command`, with a program
/// written by path resolved through the file that wrote it.
fn meter(p: &Record<'_>, paths: &mut Paths) -> Result<Option<MeterSpec>> {
    let Some(at) = p.get("meter") else {
        return Ok(None);
    };
    let record = Record::read(p.tree, at, schema::METER)?;
    let template = match record.get("template") {
        None => None,
        Some(field_at) => {
            let text: String = p.tree.typed(field_at)?;
            if !lh_core::text::valid(&text, 512) {
                return Err(p
                    .tree
                    .fail(
                        field_at,
                        "InvalidConfig",
                        "meter.template must be 1 to 512 bytes without NUL",
                    )
                    .field("template"));
            }
            Some(text)
        }
    };
    let command = match record.get("command") {
        None => None,
        Some(field_at) => {
            let mut argv: Argv = p.tree.typed(field_at)?;
            resolve_program(p.tree, field_at, &mut argv, paths)?;
            Some(argv)
        }
    };
    if template.is_none() && command.is_none() {
        return Err(p
            .tree
            .fail(
                at,
                "InvalidConfig",
                "meter needs template, command, or both",
            )
            .field("meter"));
    }
    let timeout_s = record
        .typed::<Int<1, 30>>("timeout_s")?
        .unwrap_or(Int::of::<2>());
    let max_bytes = record
        .typed::<Int<64, 4096>>("max_bytes")?
        .unwrap_or(Int::of::<512>());
    Ok(Some(MeterSpec {
        template,
        command,
        timeout_s,
        max_bytes,
    }))
}

/// A provider's declared rate windows: the response headers that say them,
/// and the command that prints them as JSON, each with its bounds. A block
/// that declares neither, or a deadline for no command, is refused.
fn limits(provider: &Record<'_>, paths: &mut Paths) -> Result<Option<limits::Spec>> {
    let Some(at) = provider.get("limits") else {
        return Ok(None);
    };
    let tree = provider.tree;
    let record = Record::read(tree, at, schema::LIMITS)?;
    let headers = match record.get("headers") {
        None => Vec::new(),
        Some(list) => windows(tree, list)?,
    };
    let command = match record.get("command") {
        None => None,
        Some(command_at) => {
            let mut argv: Argv = tree.typed(command_at)?;
            resolve_program(tree, command_at, &mut argv, paths)?;
            let timeout_s = record
                .typed::<Int<1, 30>>("timeout_s")?
                .unwrap_or(Int::of::<{ limits::TIMEOUT_S }>());
            let max_bytes = record
                .typed::<Int<512, 65_536>>("max_bytes")?
                .unwrap_or(Int::of::<{ limits::OUTPUT_LIMIT as u32 }>());
            let interval_s = record
                .typed::<Int<10, 3600>>("interval_s")?
                .unwrap_or(Int::of::<{ limits::INTERVAL_S }>());
            // Two runs never overlap: a deadline longer than the interval
            // between run beginnings would have them carry on into each other.
            if interval_s.get() < timeout_s.get() {
                let reason = "an interval is at least the deadline, or two runs would overlap";
                let at = record.get("interval_s").unwrap_or(command_at);

                return Err(tree.fail(at, "InvalidConfig", reason).field("interval_s"));
            }

            Some(limits::Command {
                argv,
                timeout_s: timeout_s.get(),
                max_bytes: max_bytes.get() as usize,
                interval_s: interval_s.get(),
            })
        }
    };

    // A deadline and a size are a command's: with none there is nothing to
    // bound.
    if command.is_none() {
        for name in ["timeout_s", "max_bytes", "interval_s"] {
            if let Some(field_at) = record.get(name) {
                let reason = "only a limits command has a deadline, a size or an interval";

                return Err(tree.fail(field_at, "InvalidConfig", reason).field(name));
            }
        }
    }
    if headers.is_empty() && command.is_none() {
        let reason = "limits needs headers, command, or both";

        return Err(tree.fail(at, "InvalidConfig", reason).field("limits"));
    }

    Ok(Some(limits::Spec { headers, command }))
}

/// The windows a provider declares, in the order written: at most
/// [`limits::WINDOWS`], each with a label that says it once and a header that
/// can be read.
fn windows(tree: &Tree, list: At<'_>) -> Result<Vec<limits::WindowSpec>> {
    let mut windows = Vec::new();
    for (index, at) in tree.items(list)?.into_iter().enumerate() {
        if index >= limits::WINDOWS {
            let reason = format!("at most {} limits windows", limits::WINDOWS);

            return Err(tree.fail(at, "InvalidConfig", &reason).field("headers"));
        }
        let record = Record::read(tree, at, schema::LIMIT_WINDOW)?;
        let label_at = record.need("label")?;
        let label: String = tree.typed(label_at)?;
        if !label_token(&label) {
            let reason = format!(
                "a window's label is 1 to {} bytes of anything but space and control",
                limits::LABEL_LIMIT
            );

            return Err(tree.fail(label_at, "InvalidConfig", &reason).field("label"));
        }
        if windows
            .iter()
            .any(|other: &limits::WindowSpec| other.label == label)
        {
            let reason = format!("`{label}` is a window already");

            return Err(tree.fail(label_at, "InvalidConfig", &reason).field("label"));
        }
        let used_at = record.need("used")?;
        let used: String = tree.typed(used_at)?;
        if !header_name(&used) {
            let reason =
                "a window's used field names one response header, 1 to 64 bytes of A-Z a-z 0-9 - _";

            return Err(tree.fail(used_at, "InvalidConfig", reason).field("used"));
        }
        let scale: Scale = tree.typed(record.need("scale")?)?;
        let reset = match record.get("reset") {
            None => None,
            Some(reset_at) => {
                let reset = Record::read(tree, reset_at, schema::LIMIT_RESET)?;
                let name_at = reset.need("header")?;
                let name: String = tree.typed(name_at)?;
                if !header_name(&name) {
                    let reason =
                        "a reset names one response header, 1 to 64 bytes of A-Z a-z 0-9 - _";

                    return Err(tree.fail(name_at, "InvalidConfig", reason).field("reset"));
                }
                let form: Form = tree.typed(reset.need("form")?)?;

                Some(limits::Reset { name, form })
            }
        };

        windows.push(limits::WindowSpec {
            label,
            used,
            scale,
            reset,
        });
    }

    Ok(windows)
}

/// Whether `label` is a window's name: 1 to [`limits::LABEL_LIMIT`] bytes,
/// none of them a space or a control.
fn label_token(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= limits::LABEL_LIMIT
        && !label.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `name` is a response header's: 1 to [`limits::NAME_LIMIT`] bytes
/// of `A-Z a-z 0-9 - _`.
fn header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= limits::NAME_LIMIT
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn launcher(tree: &Tree, record: &Record<'_>, paths: &mut Paths) -> Result<Argv> {
    let at = record.need("command")?;
    let mut argv: Argv = tree.typed(at)?;
    resolve_program(tree, at, &mut argv, paths)?;
    if argv.shell().is_err() {
        let reason = format!(
            "a shell's command is at most {} bytes, and a program written by path is absolute and plain",
            argv::LAUNCHER_LIMIT
        );
        return Err(tree.fail(at, "InvalidConfig", &reason).field("command"));
    }

    Ok(argv)
}

/// A shell that reads its command on stdin has no word for it in the argv:
/// a `{input}` there would never be read.
fn stdin_command(tree: &Tree, record: &Record<'_>, command: &Argv, input: InputMode) -> Result<()> {
    let holds = (command.args().iter()).any(|arg| arg == argv::INPUT);
    if input.is_arg() || !holds {
        return Ok(());
    }
    let reason = "a shell reading its command on stdin holds no `{input}` word";
    let at = record.need("command")?;

    Err(tree.fail(at, "InvalidConfig", reason).field("command"))
}

/// A shell's directory or target, when the record writes one: no NUL, and
/// at most `LAUNCHER_LIMIT` bytes, since a session keeps it. `nonempty`
/// refuses the empty text a directory cannot be.
fn text(
    tree: &Tree,
    record: &Record<'_>,
    name: &'static str,
    takes: &str,
    nonempty: bool,
) -> Result<Option<String>> {
    let Some(value) = record.typed::<String>(name)? else {
        return Ok(None);
    };
    shell_text(tree, record.need(name)?, &value, takes, nonempty)?;

    Ok(Some(value))
}

fn shell_text(tree: &Tree, at: At<'_>, value: &str, takes: &str, nonempty: bool) -> Result<()> {
    let empty = nonempty && value.is_empty();
    if empty || value.contains('\0') || value.len() > argv::LAUNCHER_LIMIT {
        let reason = match nonempty {
            true => format!("{takes}, 1 to {} bytes without NUL", argv::LAUNCHER_LIMIT),
            false => format!(
                "{takes}, at most {} bytes without NUL",
                argv::LAUNCHER_LIMIT
            ),
        };
        return Err(tree.fail(at, "InvalidConfig", &reason));
    }

    Ok(())
}

/// The variables a shell's commands get besides lh's own.
fn env(tree: &Tree, record: &Record<'_>) -> Result<BTreeMap<String, String>> {
    let Some(env) = record.typed::<BTreeMap<String, String>>("env")? else {
        return Ok(BTreeMap::new());
    };
    if !argv::env_kept(&env) {
        let reason = format!(
            "a shell's env is at most {} variables and {} bytes, without an empty name or one with `=` or NUL",
            argv::ENV_LIMIT,
            argv::ENV_BYTES_LIMIT
        );
        return Err(tree
            .fail(record.need("env")?, "InvalidConfig", &reason)
            .field("env"));
    }

    Ok(env)
}

/// The files that replace the descriptions of the profile's tools: `mcp`
/// and `agent`. A shell's is its record's `description`.
fn tools(p: &Record<'_>, paths: &mut Paths) -> Result<ToolDescriptions> {
    let Some(at) = p.get("tool_descriptions") else {
        return Ok(ToolDescriptions::default());
    };
    let tools = Record::read(p.tree, at, schema::TOOLS)?;

    Ok(ToolDescriptions {
        mcp: paths.optional(&tools, "mcp")?,
        agent: paths.optional(&tools, "agent")?,
    })
}

fn mounts(p: &Record<'_>, paths: &mut Paths) -> Result<BTreeMap<String, Mount>> {
    let mut mounts = BTreeMap::new();

    for (field, private) in [("mounts", false), ("private_mounts", true)] {
        let Some(at) = p.get(field) else {
            continue;
        };

        let members = p.tree.members(at).map_err(|error| error.field(field))?;
        for (key, at) in members {
            let name = scalar(key).unwrap_or_default();
            let refused = |name, reason| p.tree.fail(at.inside(key), name, reason).field(field);

            if !lh_core::conversation::server_named(name) {
                let reason = "mount names are 1 to 64 of A-Z a-z 0-9 _ -";
                return Err(refused("InvalidMountName", reason));
            }

            let dir = paths.at(p.tree, at).map_err(|error| error.field(field))?;
            if mounts.insert(name.into(), Mount { dir, private }).is_some() {
                let reason = "a mount is one of `mounts` or of `private_mounts`, not of both";
                return Err(refused("DuplicateMount", reason));
            }
        }
    }

    Ok(mounts)
}

/// Resolve each program's first word through its own giver, not the record's.
fn resolve_program(tree: &Tree, at: At<'_>, argv: &mut Argv, paths: &mut Paths) -> Result<()> {
    if argv.program().to_string_lossy().contains('/') {
        let first = tree
            .items(at)?
            .into_iter()
            .next()
            .expect("typed nonempty argv");
        argv.set_program(paths.at(tree, first)?)
            .map_err(|_| tree.fail(first, "InvalidArgv", "a program's path is text"))?;
    }
    Ok(())
}

fn policy(p: &Record<'_>, paths: &mut Paths) -> Result<Policy> {
    let Some(at) = p.get("policy") else {
        return Ok(serde_json::from_str(r#"{"agent":"allow"}"#).expect("constant policy"));
    };
    let named = lh_core::conversation::shell_named;
    let record = Record::keyed(p.tree, at, schema::POLICY, named)?;
    let mut policy: Policy = p.tree.typed(record.at)?;
    // Visit program nodes in the same written order as Policy::programs.
    for tool in record.names() {
        let at = record.get(tool).expect("a key it was written with");
        let at = p.tree.input(at)?;
        let mut nodes = Vec::new();
        match &at.node.value {
            lh_yaml::Value::List(_) => nodes.push(at),
            lh_yaml::Value::Map(_) => {
                for (_, value) in p.tree.members(at)? {
                    let value = p.tree.input(value)?;
                    if matches!(value.node.value, lh_yaml::Value::List(_)) {
                        nodes.push(value);
                    }
                }
            }
            _ => {}
        }
        for (argv, at) in policy.programs(tool).zip(nodes) {
            resolve_program(p.tree, at, argv, paths)?;
        }
    }
    Ok(policy)
}

struct Servers {
    entries: Vec<McpEntry>,
    definitions: BTreeMap<ServerName, McpServer>,
    absent: Vec<String>,
}

fn servers(p: &Record<'_>, paths: &mut Paths) -> Result<Servers> {
    let mut entries = Vec::new();
    let mut servers = BTreeMap::new();
    let mut names = BTreeSet::new();
    let mut absent = Vec::new();
    if let Some(at) = p.get("mcp") {
        for at in named_items(p.tree, at, "mcp")? {
            let (server, tools, name) = if scalar(at.node).is_some() {
                (at, None, None)
            } else {
                let selection = Record::read(p.tree, at, schema::SELECTION)?;
                (
                    selection.need("server")?,
                    selection.typed::<Vec<ToolPattern>>("tools")?,
                    selection.typed::<String>("name")?,
                )
            };
            let found = if scalar(server.node).is_some() {
                Some(p.tree.name(server)?)
            } else {
                None
            };
            let name = name
                .or_else(|| {
                    found
                        .as_ref()
                        .map(|found| found.id.rsplit('/').next().unwrap_or("").into())
                })
                .ok_or_else(|| {
                    p.tree
                        .fail(at, "InvalidConfig", "an inline server requires name")
                })?;
            let name: ServerName = name
                .try_into()
                .map_err(|error| p.tree.fail(at, "InvalidServerName", &format!("{error}")))?;
            if !names.insert(name.clone()) {
                return Err(p
                    .tree
                    .fail(at, "InvalidConfig", "duplicate visible server selection"));
            }
            let record = Record::read(
                p.tree,
                found.as_ref().map_or(server, |found| found.at),
                schema::SERVER,
            )?;
            // Still type-check an absent server's non-transport fields.
            if record.get("command").is_none() && record.get("url").is_none() {
                let _: crate::layer::McpWire = p.tree.typed(record.at)?;
                absent.push(scalar(server.node).unwrap_or(&name).to_owned());
                continue;
            }
            let wire: McpWire = p.tree.typed(record.at)?;
            let mut selected = McpServer::try_from(wire).map_err(|error| record.locate(error))?;
            match &mut selected.transport {
                McpTransport::Stdio(argv) => {
                    resolve_program(p.tree, record.need("command")?, argv, paths)?
                }
                McpTransport::Http(remote) => {
                    if let Some(argv) = &mut remote.credential_command {
                        resolve_program(p.tree, record.need("credential_command")?, argv, paths)?;
                    }
                }
            }
            for tools in
                tools.unwrap_or_else(|| vec!["*".to_owned().try_into().expect("constant pattern")])
            {
                entries.push(McpEntry {
                    server: name.clone(),
                    tools,
                });
            }
            servers.insert(name, selected);
        }
    }
    Ok(Servers {
        entries,
        definitions: servers,
        absent,
    })
}

#[derive(Default)]
struct Paths {
    confined: Vec<(PathBuf, PathBuf)>,
}

impl Paths {
    fn at(&mut self, tree: &Tree, at: At<'_>) -> Result<PathBuf> {
        let at = tree.input(at)?;
        let path = tree.path(at)?;
        if let Some(reach) = tree.reach(at) {
            self.confined.push((path.clone(), reach.to_owned()));
        }
        Ok(path)
    }

    fn optional(&mut self, record: &Record<'_>, name: &'static str) -> Result<Option<PathBuf>> {
        let Some(at) = record.get(name) else {
            return Ok(None);
        };
        let path = self
            .at(record.tree, at)
            .map_err(|error| error.field(name))?;

        Ok(Some(path))
    }

    fn list(&mut self, record: &Record<'_>, name: &'static str) -> Result<Option<Vec<PathBuf>>> {
        let Some(at) = record.get(name) else {
            return Ok(None);
        };
        let items = record.tree.items(at).map_err(|error| error.field(name))?;
        let mut paths = Vec::new();
        for at in items {
            let path = self
                .at(record.tree, at)
                .map_err(|error| error.field(name))?;
            paths.push(path);
        }

        Ok(Some(paths))
    }
}
