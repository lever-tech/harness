//! Effective settings with writing-file origins, and an inert whole-tree check.
use crate::{
    layer::McpTransport,
    prompts::Prompts,
    read,
    schema::{self, Record},
    settings::{Config, File},
    tree::{At, Tree, scalar},
};
use lh_core::error::{Error, Fact, Result};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Effective selected profile. Every row identifies its writing file and line;
/// constant defaults have the explicit synthetic origin `<constant>:0`.
pub fn show(cfg: &Config, tree: &Tree) -> Result<String> {
    let (_, selected) = read::select(tree, Some(&cfg.name))?;
    let p = Record::read(tree, selected.at, schema::PROFILE)?;
    let m = Record::read(tree, p.need("model")?, schema::MODEL)?;
    let provider = Record::read(tree, m.need("provider")?, schema::PROVIDER)?;
    let profile = &cfg.profile;
    let file = &cfg.file;
    let mut values = json!({
        "effort": profile.reasoning_effort,
        "rules": file.rules, "compact": file.compact,
        "tool_descriptions": {"shell":file.tool_descriptions.shell, "mcp":file.tool_descriptions.mcp, "agent":file.tool_descriptions.agent},
        "mcp": [], "agents": profile.agents,
        "policy": serde_json::from_str::<Value>(&file.policy.json()).expect("policy JSON"),
        "shell": profile.shell, "mounts": file.mounts,
        "compact_threshold": profile.compact_threshold, "compact_reserve": p.typed::<u32>("compact_reserve")?.unwrap_or(32000),
        "compaction": profile.compaction, "command_output_bytes": profile.command_output_bytes,
        "command_timeout_s": file.command_timeout_s, "max_running_agents":profile.max_running_agents,
        "retry_budget_s":file.retry_budget_s,
    });
    let selections: Vec<_> = file.mcp_servers.iter().map(|(name, server)| {
        let mut server_value = match &server.transport {
            McpTransport::Stdio(command) => json!({"command": command.words()}),
            McpTransport::Http(remote) => json!({
                "url": remote.url, "allow_http": remote.allow_http, "dialect": remote.dialect,
                "headers": remote.headers.keys().map(|name| (name, "<redacted>")).collect::<BTreeMap<_, _>>(),
                "credential_command": remote.credential_command.as_ref().map(|_| vec!["<redacted>"]), "oauth":remote.oauth,
            }),
        };
        server_value["timeout_s"] = json!(server.timeout_s);
        server_value.as_object_mut().expect("server object").retain(|_, value| !value.is_null());
        let tools: Vec<_> = profile.mcp.iter().filter(|entry| entry.server == *name).map(|entry| entry.tools.as_str()).collect();
        json!({"server":server_value,"name": &**name,"tools":tools})
    }).collect();
    values["mcp"] = json!(selections);
    // Policy must retain rule order, unlike an ordinary JSON map.
    let mut out = format!(
        "# effective profile {}\nprofiles:\n  {}:\n",
        json!(cfg.name),
        json!(cfg.name)
    );
    out += "    model:\n";
    let model_values = json!({
        "id":profile.model,"context_tokens":profile.context_tokens,"max_tokens":profile.max_tokens,
        "cost":profile.cost,"media":profile.media,"cache_ttl":profile.cache_ttl,
        "extra_body":profile.extra_body,"efforts":profile.reasoning_efforts,
    });
    rows(&mut out, &m, schema::MODEL, &model_values, 6, &["provider"]);
    out += "      provider:\n";
    let provider_values = json!({
        "endpoint":profile.endpoint,"wire":profile.wire,"api_key_command":profile.api_key_command,
        "ca_file":file.ca_file,"allow_http":file.allow_http,"proxy_env":file.proxy_env,
    });
    rows(
        &mut out,
        &provider,
        schema::PROVIDER,
        &provider_values,
        8,
        &[],
    );
    rows(
        &mut out,
        &p,
        schema::PROFILE,
        &values,
        4,
        &["model", "policy"],
    );
    let origin = origin(&p, "policy");
    out += &format!("    policy: {}  # {origin}\n", file.policy.json());
    Ok(out)
}

fn origin(record: &Record<'_>, name: &str) -> String {
    record
        .get(name)
        .map(|at| {
            let at = record.tree.input(at).unwrap_or(at);
            let (file, mark) = record.tree.origin(at);
            format!("{file}:{}", mark.line)
        })
        .unwrap_or_else(|| "<constant>:0".into())
}

fn rows(
    out: &mut String,
    record: &Record<'_>,
    fields: &[schema::Field],
    values: &Value,
    indent: usize,
    skip: &[&str],
) {
    for field in fields {
        if skip.contains(&field.name) {
            continue;
        }
        let value = &values[field.name];
        if value.is_null() {
            continue;
        }
        *out += &format!(
            "{:indent$}{}: {value}  # {}\n",
            "",
            field.name,
            origin(record, field.name)
        );
    }
}

/// Aggregate independent profile failures. An unused entry is a diagnostic,
/// not a schema error: a file can deliberately hold alternative models.
pub fn check(
    path: &Path,
    tree: &Tree,
    prompts: impl Fn(&File) -> Result<Prompts>,
) -> Result<String> {
    let profiles = tree.profiles()?;
    let listed: BTreeMap<_, _> = profiles
        .iter()
        .map(|(name, found)| (found.id.clone(), name.clone()))
        .collect();
    let mut reports = BTreeSet::new();
    let mut used = BTreeSet::new();
    let mut nodes = BTreeSet::new();
    let mut checked = BTreeSet::new();
    let mut todo = Vec::new();
    for (name, found) in &profiles {
        todo.push((name.clone(), found.at, found.id.clone()));
    }
    while let Some((name, at, id)) = todo.pop() {
        if !checked.insert(id.clone()) {
            continue;
        }
        if let Err(error) = references(tree, at, &id, &mut used, &mut nodes) {
            reports.insert(error.report(false));
        }
        if let Err(error) = read::inspect(path, tree, &name, at, &listed, &prompts) {
            reports.insert(error.report(false));
        }
        if let Ok(profile) = Record::read(tree, at, schema::PROFILE)
            && let Some(agents) = profile.get("agents")
        {
            let agents = tree.input(agents)?;
            if let lh_yaml::Value::List(items) = &agents.node.value {
                for node in items {
                    match tree.profile(agents.inside(node)) {
                        Ok(found) => {
                            let name = listed
                                .get(&found.id)
                                .cloned()
                                .unwrap_or_else(|| found.id.clone());
                            todo.push((name, found.at, found.id));
                        }
                        Err(error) => {
                            reports.insert(error.report(false));
                        }
                    }
                }
            }
        }
    }
    if let Some((_, first)) = profiles.first() {
        if let Err(error) = read::graph(tree, first, &listed) {
            reports.insert(error.report(false));
        }
    } else {
        reports.insert(Error::new("MissingProfile").report(false));
    }
    if tree.find("default")?.is_some()
        && let Err(error) = read::select(tree, None)
    {
        reports.insert(error.report(false));
    }
    let mut out = String::new();
    let mut unused = Vec::new();
    let entries = tree.entries()?;
    for (id, at) in &entries {
        if nodes.contains(&(at.node as *const _ as usize)) {
            used.insert(id.clone());
        }
    }
    for (id, at) in entries {
        if id == "default" || id.split('/').any(|part| part == "profiles") {
            continue;
        }
        if unused
            .iter()
            .any(|parent| id.starts_with(&format!("{parent}/")))
        {
            continue;
        }
        let reached = nodes.contains(&(at.node as *const _ as usize));
        let prefix = format!("{id}/");
        let namespace = used.contains(&id)
            || used
                .range(prefix.clone()..)
                .next()
                .is_some_and(|used| used.starts_with(&prefix));
        if !reached && !namespace {
            let (file, mark) = tree.origin(at);
            out += &format!("unused entry {id} ({file}:{})\n", mark.line);
            unused.push(id);
        }
    }
    if !reports.is_empty() {
        return Err(Error::new("InvalidConfig").with(Fact::Reason(
            reports.into_iter().collect::<Vec<_>>().join("\n") + &out,
        )));
    }
    Ok(format!(
        "Checked {} profiles ({} listed).\n{out}",
        checked.len(),
        profiles.len()
    ))
}

fn references(
    tree: &Tree,
    at: At<'_>,
    id: &str,
    used: &mut BTreeSet<String>,
    nodes: &mut BTreeSet<usize>,
) -> Result<()> {
    used.insert(id.into());
    let mut todo = vec![(at, false, true)];
    while let Some((at, named, fields)) = todo.pop() {
        if named && scalar(at.node).is_some() {
            let found = tree.name(at).or_else(|_| tree.profile(at));
            if let Ok(found) = found {
                used.insert(found.id);
                todo.push((found.at, false, fields));
            }
        }
        let at = tree.input(at)?;
        if !nodes.insert(at.node as *const _ as usize) {
            continue;
        }
        match &at.node.value {
            lh_yaml::Value::Scalar { .. } => {}
            lh_yaml::Value::Map(_) => {
                for (key, value) in tree.members(at)? {
                    let name = scalar(key);
                    let named = fields
                        && matches!(
                            name,
                            Some(
                                "model"
                                    | "provider"
                                    | "server"
                                    | "policy"
                                    | "tool_descriptions"
                                    | "agents"
                                    | "mcp"
                            )
                        );
                    let fields = fields
                        && matches!(
                            name,
                            Some("model" | "provider" | "server" | "agents" | "mcp")
                        );
                    todo.push((value, named, fields));
                }
            }
            lh_yaml::Value::List(items) => {
                todo.extend(items.iter().map(|node| (at.inside(node), named, fields)))
            }
        }
    }
    Ok(())
}
