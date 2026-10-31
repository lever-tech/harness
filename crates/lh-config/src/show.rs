//! `lh config show`: the settings a config applies, written as a config
//! file lh loads, each line saying where its value comes from.
use crate::{
    document::{Document, fold},
    layer::{DEFAULT, FILE_ONLY, Layer, keys_over_builtin},
    settings::Config,
    yaml,
};
use lh_core::error::Result;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The settings that apply with `profile`, else as `run` picks them, as
/// a config file lh loads: the file's own fields, then the profile with
/// every other field. Each line says where its value comes from: the
/// profile, the file, an include, the default built in, or what lh
/// derives. Paths are resolved; fields none of them sets are left out.
/// `documents` are the ones `cfg` was parsed from, and `home` shows a path
/// as the host names it.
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
    let selected = (parsed.iter().rev()).find_map(|(_, value)| {
        (value.get("profiles")?)
            .get(cfg.name.as_str())
            .filter(|profile| profile.is_mapping())
    });
    fn set(value: Option<&yaml::Value>) -> Option<&yaml::Value> {
        value.filter(|value| !value.is_null())
    }
    // The layer that sets `name`, and its value as written.
    let found = |name: &str| {
        if let Some(value) = set(selected.and_then(|profile| profile.get(name))) {
            return Some((yaml::flow(value), "profile".to_owned()));
        }
        let own = parsed.len() - 1;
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
    let (file, profile) = (&cfg.file, &cfg.profile);
    let json = |value: Value| value.to_string();
    let lossy = |path: &PathBuf| json!(path.to_string_lossy());
    let paths = |paths: &Vec<PathBuf>| json(paths.iter().map(lossy).collect());
    let mut top = format!("default: {}  # selected\n", json(json!(cfg.name)));
    let mut rows = String::new();
    for field in Layer::FIELDS {
        let name = field.name;
        let shown = found(name);
        // What lh resolved or derived, where the file's words would not
        // say it: paths against their file, rules in the order read, the
        // launcher a profile names or the one built in, every key's
        // actions, and the threshold the window gives.
        let value = match name {
            "default" | "profiles" | "include" => continue,
            "policy" => Some(file.policy.json()),
            "environment" => {
                let argv = &profile.environment;
                let mut words = vec![argv.program.to_string_lossy().into_owned()];
                words.extend(argv.args.iter().cloned());
                Some(json(json!(words)))
            }
            "keys" => {
                let keys = keys_over_builtin(fold(documents).keys);
                let keys: BTreeMap<String, Vec<String>> = (keys.into_iter())
                    .map(|(key, chain)| (key, chain.names()))
                    .collect();
                Some(json(json!(keys)))
            }
            "compact_threshold" => profile.compact_threshold.map(|n| n.0.to_string()),
            "rules" => file.rules.as_ref().map(paths),
            "compact" => file.compact.as_ref().map(paths),
            "resume" => file.resume.as_ref().map(paths),
            "snippets" => shown.as_ref().map(|_| paths(&cfg.ui.snippets)),
            "ca_file" => file.ca_file.as_ref().map(|path| json(lossy(path))),
            "tool_descriptions" => shown.as_ref().map(|_| {
                let tools = &file.tool_descriptions;
                let tools = [
                    ("shell", &tools.shell),
                    ("mcp", &tools.mcp),
                    ("agent", &tools.agent),
                ];
                let tools: Map<String, Value> = (tools.into_iter())
                    .filter_map(|(tool, path)| Some((tool.to_owned(), lossy(path.as_ref()?))))
                    .collect();
                json(Value::Object(tools))
            }),
            _ => shown.as_ref().map(|(value, _)| value.clone()),
        };
        let Some(value) = value else {
            continue;
        };
        let source = match (name, &shown) {
            (_, Some((_, source))) => source.as_str(),
            ("environment", None) => "default",
            _ => "derived",
        };
        match FILE_ONLY.contains(&name) {
            true => top += &format!("{name}: {value}  # {source}\n"),
            false => rows += &format!("    {name}: {value}  # {source}\n"),
        }
    }
    Ok(format!(
        "# profile {} of {}, as lh applies it\n{top}profiles:\n  {}:\n{rows}",
        json(json!(cfg.name)),
        home(&cfg.path),
        json(json!(cfg.name)),
    ))
}
