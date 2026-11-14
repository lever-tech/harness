//! Resolve schema records into the consumer-facing settings; no host I/O.
use crate::{
    layer::{
        self, McpEntry, McpServer, ModelAccess, Mount, ServerName, ToolDescriptions, ToolPattern,
    },
    prompts::Prompts,
    schema::{self, Record},
    settings::{Config, Profile},
    tree::{At, Found, Tree, scalar},
};
use lh_core::{
    argv::Argv,
    error::{Error, Fact, Result},
    json::Int,
    policy::Policy,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(crate) fn select<'a>(tree: &'a Tree, requested: Option<&str>) -> Result<(String, Found<'a>)> {
    let listed = tree.profiles()?;
    let default = tree
        .find("default")?
        .map(|found| tree.typed::<String>(found.at))
        .transpose()?;
    let name = requested.or(default.as_deref());
    if let Some(name) = name {
        if let Some((name, found)) = listed.iter().find(|(short, _)| short == name) {
            return Ok((
                name.clone(),
                Found {
                    at: found.at,
                    id: found.id.clone(),
                },
            ));
        }
        if let Some(found) = tree.find(name)? {
            let name = listed
                .iter()
                .find(|(_, other)| other.id == found.id)
                .map_or_else(|| name.to_owned(), |(name, _)| name.clone());
            return Ok((name, found));
        }
    } else if listed.len() == 1 {
        return Ok(listed.into_iter().next().expect("one profile"));
    }
    let names = listed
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

/// Record names must be resolved before input substitution erases the name
/// of an absent server or a supplied profile record.
fn named_items<'a>(tree: &'a Tree, at: At<'a>) -> Result<Vec<At<'a>>> {
    let at = tree.input(at)?;
    let lh_yaml::Value::List(items) = &at.node.value else {
        return Err(tree.fail(at, "InvalidConfig", "a list"));
    };
    Ok(items.iter().map(|node| at.inside(node)).collect())
}

fn agent<'a>(
    tree: &'a Tree,
    at: At<'a>,
    listed: &BTreeMap<String, String>,
) -> Result<(String, Found<'a>)> {
    let found = tree.profile(at)?;
    let name = listed
        .get(&found.id)
        .cloned()
        .unwrap_or_else(|| found.id.clone());
    Ok((name, found))
}

/// All listed profiles plus their reachable entries. Names resolve at each edge,
/// never relative to the selected profile. The DFS stays on the heap.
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
        let profile = Record::read(tree, found.at, schema::PROFILE)?;
        let mut children = Vec::new();
        if let Some(at) = profile.get("agents") {
            for at in named_items(tree, at)? {
                let (_, child) = agent(tree, at, listed)?;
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
    prompts: impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let (name, selected) = select(tree, requested)?;
    let names = Config::names(tree)?;
    let listed: BTreeMap<_, _> = tree
        .profiles()?
        .into_iter()
        .map(|(name, found)| (found.id, name))
        .collect();
    let nodes = graph(tree, &selected, &listed, false)?;
    let mut todo = vec![selected];
    let mut read = BTreeSet::new();
    let mut result = None;
    while let Some(found) = todo.pop() {
        if !read.insert(found.id.clone()) {
            continue;
        }
        let profile = Record::read(tree, found.at, schema::PROFILE)?;
        if let Some(at) = profile.get("agents") {
            for at in named_items(tree, at)? {
                let (_, child) = agent(tree, at, &listed)?;
                todo.push(Found {
                    at: nodes[&child.id].at,
                    id: child.id.clone(),
                });
            }
        }
        let mut cfg = resolved(path, tree, &name, &profile, &listed, &prompts)?;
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
    prompts: &impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let profile = Record::read(tree, at, schema::PROFILE)?;
    resolved(path, tree, name, &profile, listed, prompts)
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
    prompts: &impl Fn(&Profile) -> Result<Prompts>,
) -> Result<Config> {
    let m = Record::read(tree, p.need("model")?, schema::MODEL).map_err(model_name)?;
    let provider = Record::read(tree, m.need("provider")?, schema::PROVIDER)?;
    let context_tokens: Option<Int<1, 1_000_000_000>> = m.typed("context_tokens")?;
    let reserve: Int<1, 1_000_000_000> = p.typed("compact_reserve")?.unwrap_or(Int(32000));
    let room = context_tokens.map(|window| Int(window.0.saturating_sub(reserve.0).max(1)));
    let model: String = tree.typed(m.need("id")?)?;
    let mut shell: String = p.typed("shell")?.unwrap_or_else(|| layer::SHELL.into());
    if shell.trim().is_empty() || shell.len() > 4096 || shell.contains('\0') {
        return Err(tree
            .fail(
                p.get("shell").unwrap_or(p.at),
                "InvalidConfig",
                "invalid shell command",
            )
            .field("shell"));
    }
    let mut paths = Paths::default();
    let selected = servers(p, &mut paths)?;
    let agents = p
        .get("agents")
        .map(|at| {
            named_items(tree, at)?
                .into_iter()
                .map(|at| agent(tree, at, listed).map(|(name, _)| name))
                .collect()
        })
        .transpose()?
        .unwrap_or_default();
    let profile = Profile {
        endpoint: tree.typed(provider.need("endpoint")?)?,
        configured_model: model.clone(),
        id: model,
        wire: provider.typed("wire")?.unwrap_or_default(),
        api_key_command: provider.typed("api_key_command")?,
        context_tokens,
        max_tokens: m.typed("max_tokens")?,
        cost: m.typed("cost")?,
        media: m.typed("media")?.unwrap_or_default(),
        cache_ttl: m.typed("cache_ttl")?,
        extra_body: m.typed("extra_body")?,
        efforts: m.typed("efforts")?,
        effort: p.typed("effort")?,
        compact_threshold: p.typed("compact_threshold")?.or(room),
        compaction: p.typed("compaction")?.unwrap_or_default(),
        command_output_bytes: p.typed("command_output_bytes")?.unwrap_or(Int(32768)),
        max_running_agents: p.typed("max_running_agents")?.unwrap_or(Int(32)),
        shell: std::mem::take(&mut shell),
        mcp: selected.entries,
        agents,
        rules: paths.list(p, "rules")?,
        compact: paths.list(p, "compact")?,
        tool_descriptions: tools(p, &mut paths)?,
        mounts: mounts(p, &mut paths)?,
        policy: policy(p, &mut paths)?,
        ca_file: paths.optional(&provider, "ca_file")?,
        allow_http: provider.typed("allow_http")?.unwrap_or(false),
        proxy_env: provider.typed("proxy_env")?.unwrap_or(false),
        command_timeout_s: p.typed("command_timeout_s")?.unwrap_or(Int(60)),
        retry_budget_s: p
            .typed::<Int<0, 1800>>("retry_budget_s")?
            .unwrap_or(Int(300))
            .0,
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
    };
    cfg.validate().map_err(|error| {
        let field = error.facts().iter().find_map(|fact| match fact {
            Fact::Field(name) => Some(*name),
            _ => None,
        });
        match field {
            Some("endpoint" | "api_key_command") => provider.locate(error),
            Some("model" | "max_tokens" | "cache_ttl" | "reasoning_efforts" | "cost" | "media") => {
                m.locate(error)
            }
            None if error.name() == "InvalidExtraBody" => m.locate(error),
            _ => p.locate(error),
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
    let p = Record::read(tree, selected.at, schema::PROFILE)?;
    let model = Record::read(tree, p.need("model")?, schema::MODEL).map_err(model_name)?;
    let _: String = tree.typed(model.need("id")?)?;
    let provider = Record::read(tree, model.need("provider")?, schema::PROVIDER)?;
    let _: String = tree.typed(provider.need("endpoint")?)?;
    let mut paths = Paths::default();
    servers(&p, &mut paths)?;
    paths.list(&p, "rules")?;
    paths.list(&p, "compact")?;
    tools(&p, &mut paths)?;
    mounts(&p, &mut paths)?;
    policy(&p, &mut paths)?;
    let ca = paths.optional(&provider, "ca_file")?;
    let _: Option<bool> = provider.typed("allow_http")?;
    let proxy = provider.typed("proxy_env")?.unwrap_or(false);
    let _: Option<Int<1, { lh_core::conversation::TIMEOUT_LIMIT }>> =
        p.typed("command_timeout_s")?;
    let _: Option<Int<0, 1800>> = p.typed("retry_budget_s")?;
    confined(&paths.confined)?;
    Ok((ca, proxy))
}

fn tools(p: &Record<'_>, paths: &mut Paths) -> Result<ToolDescriptions> {
    let Some(at) = p.get("tool_descriptions") else {
        return Ok(ToolDescriptions::default());
    };
    let tools = Record::read(p.tree, at, schema::TOOLS)?;
    Ok(ToolDescriptions {
        shell: paths.optional(&tools, "shell")?,
        mcp: paths.optional(&tools, "mcp")?,
        agent: paths.optional(&tools, "agent")?,
    })
}

fn mounts(p: &Record<'_>, paths: &mut Paths) -> Result<BTreeMap<String, Mount>> {
    let mut mounts = BTreeMap::new();
    if let Some(at) = p.get("mounts") {
        for (key, at) in p.tree.members(at)? {
            let name = scalar(key).unwrap_or_default();
            if !lh_core::conversation::server_named(name) {
                return Err(p
                    .tree
                    .fail(
                        at.inside(key),
                        "InvalidMountName",
                        "mount names are 1 to 64 of A-Z a-z 0-9 _ -",
                    )
                    .field("mounts"));
            }
            let at = p.tree.input(at)?;
            let mount = if scalar(at.node).is_some() {
                Mount {
                    dir: paths.at(p.tree, at)?,
                    model: ModelAccess::Read,
                }
            } else {
                let record = Record::read(p.tree, at, schema::MOUNT)?;
                Mount {
                    dir: paths.at(p.tree, record.need("dir")?)?,
                    model: record.typed("model")?.unwrap_or_default(),
                }
            };
            mounts.insert(name.into(), mount);
        }
    }
    Ok(mounts)
}

/// Resolve each program's first word through its own giver, not the record's.
fn command(tree: &Tree, at: At<'_>, argv: &mut Argv, paths: &mut Paths) -> Result<()> {
    if argv.program.to_string_lossy().contains('/') {
        let first = tree
            .items(at)?
            .into_iter()
            .next()
            .expect("typed nonempty argv");
        argv.program = paths.at(tree, first)?;
    }
    Ok(())
}

fn policy(p: &Record<'_>, paths: &mut Paths) -> Result<Policy> {
    let Some(at) = p.get("policy") else {
        return Ok(serde_json::from_str(r#"{"agent":"allow"}"#).expect("constant policy"));
    };
    let record = Record::read(p.tree, at, schema::POLICY)?;
    let mut policy: Policy = p.tree.typed(record.at)?;
    // Visit program nodes in the same written order as Policy::programs.
    for tool in ["shell", "mcp", "agent"] {
        let Some(at) = record.get(tool) else {
            continue;
        };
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
        let programs = match tool {
            "shell" => &mut policy.shell,
            "mcp" => &mut policy.mcp,
            _ => &mut policy.agent,
        };
        // Rules expose their programs through the existing Policy API.
        let mut one = Policy::default();
        std::mem::swap(&mut one.shell, programs);
        for (argv, at) in one.programs().zip(nodes) {
            command(p.tree, at, argv, paths)?;
        }
        std::mem::swap(&mut one.shell, programs);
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
        for at in named_items(p.tree, at)? {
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
            let wire: layer::McpWire = p.tree.typed(record.at)?;
            let mut selected = McpServer::try_from(wire).map_err(|error| record.locate(error))?;
            match &mut selected.transport {
                layer::McpTransport::Stdio(argv) => {
                    command(p.tree, record.need("command")?, argv, paths)?
                }
                layer::McpTransport::Http(remote) => {
                    if let Some(argv) = &mut remote.credential_command {
                        command(p.tree, record.need("credential_command")?, argv, paths)?;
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

    fn optional(&mut self, record: &Record<'_>, name: &str) -> Result<Option<PathBuf>> {
        record
            .get(name)
            .map(|at| self.at(record.tree, at))
            .transpose()
    }

    fn list(&mut self, record: &Record<'_>, name: &str) -> Result<Option<Vec<PathBuf>>> {
        record
            .get(name)
            .map(|at| {
                record
                    .tree
                    .items(at)?
                    .into_iter()
                    .map(|at| self.at(record.tree, at))
                    .collect()
            })
            .transpose()
    }
}
