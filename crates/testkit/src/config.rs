/// Translate the test fixtures' flat settings into closed profile/model/provider records.
/// This is test-only notation, not a second production configuration format.
pub fn config(value: Value) -> Value {
    fn profile(mut value: Value, shared: &serde_json::Map<String, Value>) -> Value {
        let map = value.as_object_mut().expect("fixture profile");
        let resolved = map.get("model").is_some_and(Value::is_object);
        for (key, value) in shared {
            if resolved {
                map.insert(key.clone(), value.clone());
            } else {
                map.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        let existing = map.remove("model");
        let mut model = existing
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(Value::String(id)) = existing {
            model.insert("id".into(), json!(id));
        }
        let mut provider = model
            .remove("provider")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        for key in [
            "endpoint",
            "wire",
            "api_key_command",
            "ca_file",
            "allow_http",
            "proxy_env",
        ] {
            if let Some(value) = map.remove(key) {
                provider.insert(key.into(), value);
            }
        }
        for key in [
            "max_tokens",
            "cache_ttl",
            "cost",
            "context_tokens",
            "extra_body",
            "media",
        ] {
            if let Some(value) = map.remove(key) {
                model.insert(key.into(), value);
            }
        }
        if let Some(value) = map.remove("reasoning_efforts") {
            model.insert("efforts".into(), value);
        }
        if let Some(value) = map.remove("reasoning_effort") {
            map.insert("effort".into(), value);
        }
        model.insert("provider".into(), Value::Object(provider));
        map.insert("model".into(), Value::Object(model));
        map.remove("hidden");

        // A fixture's `shell` is the line of the one shell of that name.
        if let Some(line) = map.remove("shell") {
            let one = json!({"shell": line});
            map.entry("shells").or_insert(one);
        }
        if let Some(entries) = map.get_mut("mcp").and_then(Value::as_array_mut) {
            for entry in entries.iter_mut() {
                let Some(text) = entry.as_str() else {
                    continue;
                };
                let (server, pattern) = text.split_once(' ').unwrap_or((text, "*"));
                *entry = json!({"server": format!("servers/{server}"), "tools": [pattern]});
            }
            let mut combined: Vec<Value> = Vec::new();
            for entry in std::mem::take(entries) {
                if let Some(previous) = combined.iter_mut().find(|other| {
                    other["server"] == entry["server"] && other["name"] == entry["name"]
                }) {
                    previous["tools"]
                        .as_array_mut()
                        .unwrap()
                        .extend(entry["tools"].as_array().unwrap().iter().cloned());
                } else {
                    combined.push(entry);
                }
            }
            *entries = combined;
        }
        value
    }
    let mut map = value.as_object().expect("fixture config").clone();
    map.remove("version");
    let mut default = map.remove("default");
    let servers = map.remove("mcp_servers");
    let profiles = map.remove("profiles");
    let profiles: serde_json::Map<String, Value> = match profiles {
        Some(Value::Object(profiles)) => profiles
            .into_iter()
            .map(|(name, p)| (name, profile(p, &map)))
            .collect(),
        None => serde_json::Map::from_iter([(
            "fixture".into(),
            profile(Value::Object(map), &serde_json::Map::new()),
        )]),
        _ => panic!("fixture profiles"),
    };
    if default.is_none() && profiles.contains_key("fixture") {
        default = Some(json!("fixture"));
    }
    let mut result = json!({"profiles": profiles});
    if let Some(default) = default {
        result["default"] = default;
    }
    if let Some(servers) = servers {
        result["servers"] = servers;
    }
    result
}
