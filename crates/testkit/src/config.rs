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

/// A closed `Profile` record with `model.provider.wire` set.
pub fn profile_wire(model_id: &str, endpoint: &str, wire: &str) -> Value {
    json!({
        "model": {
            "id": model_id,
            "provider": {
                "endpoint": endpoint,
                "wire": wire,
            },
        },
    })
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
