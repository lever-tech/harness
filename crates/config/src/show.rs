//! `lh config show`: the settings a config applies, written as a config
//! file lh loads, each line saying where its value comes from.
use crate::{
    document::{Document, fold},
    layer::{DEFAULT, FILE_ONLY, Layer, PROFILE_ONLY, builtin, keys_over_builtin},
    settings::Config,
    yaml,
};
use lh_core::error::Result;
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::Path};

/// The settings that apply with `profile`, else as `run` picks them, as
/// a config file lh loads: file fields, the expanded selected profile and
/// the other profiles it may delegate to or explicitly select. Each line
/// names its origin. Original shared fields preserve those other profiles'
/// inheritance; their own settings need not be valid until selected.
/// `documents` are the ones `cfg` parsed from; no file is reopened.
pub fn show(
    cfg: &Config,
    documents: &[Document],
    home: impl Fn(&Path) -> String,
) -> Result<String> {
    let parsed = (documents.iter())
        .map(|document| {
            let bytes = document.source.as_bytes();
            let value = yaml::value(bytes).map_err(|error| error.quote(bytes))?;
            Ok((document, value))
        })
        .collect::<Result<Vec<_>>>()?;
    let default = yaml::value(DEFAULT.as_bytes())?;
    let mut shared = fold(documents);
    let profiles = shared.profiles.take().unwrap_or_default();
    let mut selected = profiles[&cfg.name]
        .clone()
        .over(shared.clone())
        .over(builtin());
    selected.keys = Some(keys_over_builtin(shared.keys.clone()));
    // Profiles replace the whole map, not each profile or its fields.
    let written_profiles = parsed
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("profiles").filter(|profiles| !profiles.is_null()));
    // The layer that sets `name`, and its value as written.
    let found = |name: &str, profile: Option<&str>| {
        fn set(value: Option<&yaml::Value>) -> Option<&yaml::Value> {
            value.filter(|value| !value.is_null())
        }
        let own = parsed.len() - 1;
        if let Some(value) =
            profile.and_then(|profile| set(written_profiles?.get(profile)?.get(name)))
        {
            return Some((yaml::flow(value), "profile".to_owned()));
        }
        for (index, (document, value)) in parsed.iter().enumerate().rev() {
            if let Some(value) = set(value.get(name)) {
                let source = match index == own {
                    true => "file".to_owned(),
                    false => home(&document.path),
                };
                return Some((yaml::flow(value), source));
            }
        }
        set(default.get(name)).map(|value| (yaml::flow(value), "default".to_owned()))
    };
    let mut top = format!("default: {}  # selected\n", json!(cfg.name));
    let mut rows = String::new();
    for field in Layer::FIELDS {
        let name = field.name;
        if matches!(name, "default" | "profiles" | "include") {
            continue;
        }
        let shown = found(name, Some(&cfg.name));
        let value = match name {
            "compact_threshold" => cfg.profile.compact_threshold.map(|n| n.0.to_string()),
            _ => {
                resolved(name, &selected).or_else(|| shown.as_ref().map(|(value, _)| value.clone()))
            }
        };
        let Some(value) = value else {
            continue;
        };
        let source = match &shown {
            Some((_, source)) => source.as_str(),
            None if name == "shell" => "default",
            None => "derived",
        };
        match FILE_ONLY.contains(&name) {
            true => top += &format!("{name}: {value}  # {source}\n"),
            false => rows += &format!("    {name}: {value}  # {source}\n"),
        }
    }
    // Moving every shared setting into the selected profile alone changes
    // what its children inherit. Keep the original shared layer as well.
    for field in Layer::FIELDS {
        let name = field.name;
        if FILE_ONLY.contains(&name) || PROFILE_ONLY.contains(&name) || !shared.sets(name) {
            continue;
        }
        if let Some((written, source)) = found(name, None) {
            let value = resolved(name, &shared).unwrap_or(written);
            top += &format!("{name}: {value}  # {source}\n");
        }
    }
    let mut out = format!(
        "# profile {} of {}, as lh applies it\n{top}profiles:\n  {}:\n{rows}",
        json!(cfg.name),
        home(&cfg.path),
        json!(cfg.name),
    );
    // Retain profiles without loading their prompts or requiring unused
    // placeholder models to validate. Resolve paths from their original Layer.
    for (profile, layer) in profiles.iter().filter(|(name, _)| **name != cfg.name) {
        let mut rows = String::new();
        for field in Layer::FIELDS {
            let name = field.name;
            if layer.sets(name)
                && let Some((written, source)) = found(name, Some(profile))
            {
                let value = resolved(name, layer).unwrap_or(written);
                rows += &format!("    {name}: {value}  # {source}\n");
            }
        }
        if rows.is_empty() {
            out += &format!("  {}: {{}}\n", json!(profile));
        } else {
            out += &format!("  {}:\n{rows}", json!(profile));
        }
    }
    Ok(out)
}

/// Fields whose resolved representation differs from the source. Reuse the
/// same projection for shared, selected and nonselected layers; other fields
/// retain the YAML parser's spelling, including ordered policy rules.
fn resolved(name: &str, layer: &Layer) -> Option<String> {
    let paths = |paths: &Vec<std::path::PathBuf>| {
        json!(
            paths
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
        )
        .to_string()
    };
    match name {
        "policy" => layer.policy.as_ref().map(|policy| policy.json()),
        "shell" => layer.shell.as_ref().map(|shell| json!(shell).to_string()),
        "keys" => layer.keys.as_ref().map(|keys| {
            let keys: BTreeMap<String, Vec<String>> = keys
                .iter()
                .map(|(key, chain)| (key.clone(), chain.clone().names()))
                .collect();
            json!(keys).to_string()
        }),
        "rules" => layer.rules.as_ref().map(paths),
        "compact" => layer.compact.as_ref().map(paths),
        "mounts" => layer
            .mounts
            .as_ref()
            .map(|mounts| json!(mounts).to_string()),

        "ca_file" => layer
            .ca_file
            .as_ref()
            .map(|path| json!(path.to_string_lossy()).to_string()),
        "tool_descriptions" => layer.tool_descriptions.as_ref().map(|tools| {
            let tools: Map<String, Value> = [
                ("shell", &tools.shell),
                ("mcp", &tools.mcp),
                ("agent", &tools.agent),
            ]
            .into_iter()
            .filter_map(|(tool, path)| {
                Some((tool.to_owned(), json!(path.as_ref()?.to_string_lossy())))
            })
            .collect();
            Value::Object(tools).to_string()
        }),
        "mcp_servers" => layer.mcp_servers.as_ref().map(|servers| {
            let servers: BTreeMap<&str, Value> = servers
                .iter()
                .map(|(name, server)| {
                    let mut shown = match &server.transport {
                        crate::layer::McpTransport::Stdio(command) => json!({"command": command.words()}),
                        crate::layer::McpTransport::Http(remote) => json!({
                            "url": remote.url,
                            "allow_http": remote.allow_http,
                            "dialect": remote.dialect,
                            "credential_command": remote.credential_command.as_ref().map(|_| vec!["<redacted>"]),
                            "oauth": remote.oauth,
                            "headers": remote.headers.keys().map(|name| (name, "<redacted>")).collect::<BTreeMap<_, _>>(),
                        }),
                    };

                    // A deadline the file sets is part of what applies.
                    if let Some(timeout) = server.timeout_s {
                        shown["timeout_s"] = json!(timeout.0);
                    }
                    (&**name, shown)
                })
                .collect();
            json!(servers).to_string()
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_header_values_are_never_shown() {
        let layer: Layer = serde_json::from_value(json!({"mcp_servers":{"remote":{
            "url":"https://mcp.invalid/rpc", "headers":{"Authorization":"Bearer synthetic-secret"}
        }}}))
        .unwrap();
        let shown = resolved("mcp_servers", &layer).unwrap();
        assert!(shown.contains("Authorization"));
        assert!(shown.contains("<redacted>"));
        assert!(!shown.contains("synthetic-secret"));
    }
}
