/// A closed `Profile` record with the required `model` and `provider` fields.
pub fn profile(model_id: &str, endpoint: &str) -> Value {
    json!({
        "model": {
            "id": model_id,
            "provider": {
                "endpoint": endpoint,
            },
        },
    })
}

/// Applies `patch` fields onto a closed `Profile` record, recursively merging
/// `model` and `model.provider` objects and removing keys set to `null`.
pub fn merge_profile(target: &mut Value, patch: Value) {
    for (key, value) in patch.as_object().unwrap() {
        if value.is_null() {
            target.as_object_mut().unwrap().remove(key);
        } else if (key == "model" || key == "provider")
            && target.get(key).is_some_and(Value::is_object)
            && value.is_object()
        {
            merge_profile(&mut target[key], value.clone());
        } else {
            target[key] = value.clone();
        }
    }
}

/// A single-profile configuration (`default: "fixture"`, `profiles.fixture`).
pub fn single(profile: Value) -> Value {
    json!({
        "default": "fixture",
        "profiles": {
            "fixture": profile,
        },
    })
}

/// A `ShellSelection` record for `profile.shells`.
pub fn shell_entry(name: &str, shell: Value) -> Value {
    json!({
        "name": name,
        "shell": shell,
    })
}

/// A single-entry `profile.shells` list naming `shell` as `shell`.
pub fn default_shell(shell: Value) -> Value {
    json!([shell_entry(SHELL, shell)])
}
