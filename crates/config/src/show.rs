//! Effective settings with writing-file origins and root-relative path values.
use crate::{
    layer::{McpTransport, ShellSpec},
    read,
    schema::{self, Record},
    settings::Config,
    tree::Tree,
};
use lh_core::{error::Result, usage::Billing};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

/// Effective selected profile. Every row identifies its writing file and line;
/// constants say `default`; unset and empty defaults are omitted.
pub fn show(cfg: &Config, tree: &Tree, home: impl Fn(&Path) -> String) -> Result<String> {
    let (_, selected) = read::select(tree, Some(&cfg.name))?;
    let p = read::profile(tree, selected.at)?;
    let m = read::model_record(tree, &p, None)?;
    let provider = Record::read(tree, m.need("provider")?, schema::PROVIDER)?;
    let root = home(&cfg.path);
    let prefix = root.rfind('/').map_or("", |end| &root[..=end]);
    let path_value = |path: &Path| short(&home(path), prefix).to_owned();
    let profile = &cfg.profile;
    let mounts = |private| {
        (profile.mounts.iter())
            .filter(|(_, mount)| mount.private == private)
            .map(|(name, mount)| (name, path_value(&mount.dir)))
            .collect::<BTreeMap<_, _>>()
    };
    let tools = &profile.tool_descriptions;
    let described: BTreeMap<_, _> = [("mcp", tools.mcp.as_ref()), ("agent", tools.agent.as_ref())]
        .into_iter()
        .map(|(name, path)| (name, path.map(|path| path_value(path))))
        .collect();
    let selections: Vec<_> = profile
        .mcp_servers
        .iter()
        .map(|(name, server)| {
            let mut server_value = match &server.transport {
                McpTransport::Stdio(command) => {
                    let mut words = command.words();
                    if command.program.is_absolute() {
                        words[0] = path_value(&command.program);
                    }
                    json!({"command": words})
                }
                McpTransport::Http(remote) => json!({
                    "url": remote.url,
                    "allow_http": remote.allow_http,
                    "dialect": remote.dialect,
                    "headers": remote
                        .headers
                        .keys()
                        .map(|name| (name, "<redacted>"))
                        .collect::<BTreeMap<_, _>>(),
                    "credential_command": remote
                        .credential_command
                        .as_ref()
                        .map(|_| vec!["<redacted>"]),
                    "oauth": remote.oauth,
                }),
            };
            server_value["timeout_s"] = json!(server.timeout_s);
            server_value
                .as_object_mut()
                .expect("server object")
                .retain(|_, value| !value.is_null());
            let tools: Vec<_> = profile
                .mcp
                .iter()
                .filter(|entry| entry.server == *name)
                .map(|entry| entry.tools.as_str())
                .collect();
            json!({"server": server_value, "name": &**name, "tools": tools})
        })
        .collect();
    let rules = profile.rules.as_ref().map(|paths| {
        paths
            .iter()
            .map(|path| path_value(path))
            .collect::<Vec<_>>()
    });
    let compact = profile.compact.as_ref().map(|paths| {
        paths
            .iter()
            .map(|path| path_value(path))
            .collect::<Vec<_>>()
    });
    // An aliased agent is written back as the selection that shadows it. An
    // agent that names its own model or effort is written back with them; one
    // that takes its parent's is not, since the file does not name it.
    let listed: BTreeMap<_, _> = tree
        .profiles()?
        .into_iter()
        .map(|(name, found)| (found.id, name))
        .collect();
    let entry_models = read::entry_models(tree, selected.at, &listed)?;
    let entry_efforts = read::entry_efforts(tree, selected.at, &listed)?;
    let agents: Vec<Value> = profile
        .agents
        .iter()
        .map(|name| {
            let target = profile.agent_targets.get(name);
            let model = entry_models.get(name);
            let effort = entry_efforts.get(name);
            if model.is_none() && effort.is_none() && target.is_none() {
                return json!(name);
            }
            let target = target.map_or(name.as_str(), String::as_str);
            let mut selection = json!({"profile": target, "name": name});
            if let Some(model) = model {
                selection["model"] = json!(model);
            }
            if let Some(effort) = effort {
                selection["effort"] = json!(effort);
            }
            selection
        })
        .collect();
    let values = json!({
        "description": profile.description,
        "rules": rules,
        "compact": compact,
        "tool_descriptions": described,
        "mcp": selections,
        "agents": agents,
        "mounts": mounts(false),
        "private_mounts": mounts(true),
        "compact_reserve": profile.compact_reserve,
        "compaction": profile.compaction,
        "meter": profile.meter.as_ref().map(|meter| json!({
            "template": meter.template,
            "command": meter.command.as_ref().map(|argv| {
                let mut words = argv.words();
                if argv.program.is_absolute() {
                    words[0] = path_value(&argv.program);
                }
                words
            }),
            "timeout_s": meter.timeout_s,
            "max_bytes": meter.max_bytes,
        })),
        "hidden": profile.hidden,
        "max_running_agents": profile.max_running_agents,
        "retry_budget_s": profile.retry_budget_s,
    });
    let mut out = format!("# profile {} of {root}\n", cfg.name);
    out += "model:\n";
    let model_values = json!({
        "id": profile.id,
        "context_tokens": profile.context_tokens,
        "max_tokens": profile.max_tokens,
        "cost": profile.cost,
        "billing": m.typed::<Billing>("billing")?,
        "media": profile.media,
        "cache_ttl": profile.effective_cache_ttl(),
        "extra_body": profile.extra_body,
        "efforts": profile.efforts,
        "default_effort": profile.effort,
        "compact_threshold": profile.compact_threshold,
    });
    rows(
        &mut out,
        &m,
        schema::MODEL,
        &model_values,
        2,
        &["provider"],
        prefix,
    );

    out += "  provider:\n";
    let dialect = (!profile.dialect.is_standard() || provider.get("dialect").is_some())
        .then_some(profile.dialect);
    let provider_values = json!({
        "endpoint": profile.endpoint,
        "wire": profile.wire,
        "dialect": dialect,
        "api_key_command": profile.api_key_command,
        "headers": (profile.headers.keys())
            .map(|name| (name, "<redacted>"))
            .collect::<BTreeMap<_, _>>(),
        "ca_file": profile.ca_file.as_ref().map(|path| path_value(path)),
        "allow_http": profile.allow_http,
        "proxy_env": profile.proxy_env,
        "billing": provider.typed::<Billing>("billing")?,
        "limits": profile.limits,
    });
    rows(
        &mut out,
        &provider,
        schema::PROVIDER,
        &provider_values,
        4,
        &[],
        prefix,
    );
    rows(
        &mut out,
        &p,
        schema::PROFILE,
        &values,
        0,
        &["model", "policy", "shells"],
        prefix,
    );
    // What the preference came to, when the role wrote one: the model's own
    // effort is a line of the model above.
    if p.get("effort").is_some()
        && let Some(effort) = profile.effort
    {
        out += &format!(
            "effort: {}  # {}\n",
            json!(effort),
            origin(&p, "effort", prefix)
        );
    }
    for server in &profile.absent_servers {
        out += &format!("# {server}: absent\n");
    }
    let mut policy = profile.policy.clone();
    let tools: Vec<String> = policy.tools().map(str::to_owned).collect();
    for tool in &tools {
        for argv in policy.programs(tool) {
            if argv.program.is_absolute() {
                argv.program = path_value(&argv.program).into();
            }
        }
    }

    // The shells and each tool's rules are in the order written, which an
    // ordinary JSON map would sort.
    let shells: Vec<Value> = (profile.shells.iter())
        .map(|shell| shell_value(shell, &path_value))
        .collect();
    let written = origin(&p, "shells", prefix);
    out += &format!("shells: {}  # {written}\n", json!(shells));

    let origin = origin(&p, "policy", prefix);
    out += &format!("policy: {}  # {origin}\n", policy.json());
    Ok(out)
}

/// A shell as `show` prints it: what its commands run through, and where.
/// A field it leaves to the default is left out, and the values of `env` are
/// redacted as a server's headers are: a variable may hold a key.
fn shell_value(shell: &ShellSpec, path_value: &impl Fn(&Path) -> String) -> Value {
    let mut words = shell.command.words();
    if shell.command.program.is_absolute() {
        words[0] = path_value(&shell.command.program);
    }
    let description = shell.description.as_ref().map(|path| path_value(path));
    let mut value = json!({
        "name": shell.name,
        "command": words,
        "cwd": shell.cwd,
        "target": shell.target,
        "input": shell.input,
        "env": (shell.env.keys()).map(|name| (name, "<redacted>")).collect::<BTreeMap<_, _>>(),
        "description": description,
        "timeout_s": shell.timeout_s,
        "max_timeout_s": shell.max_timeout_s,
        "output_bytes": shell.output_bytes,
    });
    let members = value.as_object_mut().expect("a shell record");
    members.retain(|_, member| !member.is_null() && !empty(member));

    value
}

fn short<'a>(label: &'a str, prefix: &str) -> &'a str {
    label.strip_prefix(prefix).unwrap_or(label)
}

fn origin(record: &Record<'_>, name: &str, prefix: &str) -> String {
    record
        .get(name)
        .map(|at| {
            let at = record.tree.input(at).unwrap_or(at);
            let (file, mark) = record.tree.origin(at);
            format!("{}:{}", short(file, prefix), mark.line)
        })
        .unwrap_or_else(|| "default".into())
}

fn rows(
    out: &mut String,
    record: &Record<'_>,
    fields: &[schema::Field],
    values: &Value,
    indent: usize,
    skip: &[&str],
    prefix: &str,
) {
    for field in fields {
        if skip.contains(&field.name) {
            continue;
        }
        let value = &values[field.name];
        if value.is_null()
            || empty(value) && !matches!(field.name, "rules" | "compact" | "efforts" | "extra_body")
        {
            continue;
        }
        *out += &format!(
            "{:indent$}{}: {value}  # {}\n",
            "",
            field.name,
            origin(record, field.name, prefix)
        );
    }
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(members) => members.values().all(empty),
        _ => false,
    }
}
