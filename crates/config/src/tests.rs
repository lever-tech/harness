//! The settings as `lh-config` parses them from text, with no file read.
use crate::{
    layer::*,
    manual::*,
    prompts::{AGENT, INSTRUCTIONS, MCP, Prompts},
    settings::Config,
    tree::{Source, Tree},
};
use lh_core::{
    error::{Error, Result},
    json::Int,
    model::{CacheTtl, Effort},
};
use serde_json::{Value, json};
use std::path::Path;

/// The settings in `value`, as the only file at `/tmp/config.yaml`, with
/// the built-in prompts.
fn config(value: Value) -> Result<Config> {
    load(None, value.to_string())
}
/// The settings in `source`, as the only file at `/tmp/config.yaml`, with `profile`.
fn load(profile: Option<&str>, source: impl ToString) -> Result<Config> {
    from_source(Path::new("/tmp/config.yaml"), profile, &source.to_string())
}
fn from_source(path: &Path, profile: Option<&str>, source: &str) -> Result<Config> {
    let tree = Tree::load(path, &mut |path| {
        Ok(Source {
            path: path.to_owned(),
            label: path.display().to_string(),
            text: source.into(),
        })
    })?;
    let prompts = Prompts {
        instructions: INSTRUCTIONS.to_owned(),
        compact: "Summarize.".to_owned(),
        shells: Default::default(),
        mcp: MCP.to_owned(),
        agent: AGENT.to_owned(),
        mounts: String::new(),
    };
    Config::parse(path, &tree, profile, |_| Ok(prompts.clone()))
}
fn failure(value: Value) -> Error {
    config(value).err().unwrap()
}
fn error(value: Value) -> &'static str {
    failure(value).name()
}
/// Asserts `value` fails as `name`, with a report that says `field`.
fn refused(value: Value, name: &str, field: &str) {
    let error = failure(value);
    assert_eq!(error.name(), name, "{error}");
    assert!(error.report(false).contains(field), "{field}: {error}");
}
/// `base` with the fields of `fields` added.
fn merged(mut base: Value, fields: Value) -> Value {
    (base.as_object_mut().unwrap()).extend(fields.as_object().unwrap().clone());
    base
}
/// A file with one profile `a`: a valid endpoint and model plus `fields`.
fn profile(fields: Value) -> Value {
    let mut p = fields.as_object().unwrap().clone();
    let mut provider = json!({"endpoint":"https://provider.invalid/x"});
    for field in crate::schema::PROVIDER {
        if let Some(value) = p.remove(field.name) {
            provider[field.name] = value;
        }
    }
    let mut model = json!({"id":"m", "provider":provider});
    for field in crate::schema::MODEL {
        if let Some(value) = p.remove(field.name) {
            model[field.name] = value;
        }
    }
    p.insert("model".into(), model);
    json!({"profiles":{"a":p}})
}
/// The settings of a one-profile file with `fields` in the profile.
fn ok(fields: Value) -> Config {
    config(profile(fields)).unwrap()
}
/// The settings of a one-profile file with `fields` at the file's top.
fn top(fields: Value) -> Result<Config> {
    config(profile(fields))
}
/// The values of the JSON array `values`.
fn each(values: Value) -> Vec<Value> {
    serde_json::from_value(values).unwrap()
}
/// A Claude profile with `fields`.
fn claude(fields: Value) -> Value {
    let base = json!({"wire": "anthropic_messages", "max_tokens": 1000});
    merged(base, fields)
}

#[test]
fn a_file_that_sets_no_policy_gets_the_default_which_allows_agent_calls() {
    assert_eq!(ok(json!({})).profile.policy.json(), r#"{"agent": "allow"}"#);
    // A policy the file sets replaces the default's whole.
    let cfg = ok(json!({"policy": {"shell": "allow"}}));
    assert_eq!(cfg.profile.policy.json(), r#"{"shell": "allow"}"#);
}

#[test]
fn compaction_starts_32k_tokens_before_the_window_ends() {
    let threshold = |fields: Value| ok(fields).profile.compact_threshold.map(|n| n.0);
    // The reply cap is not part of the reserve, and it is never below one token.
    let cases = json!([
        [{}, null],
        [{"context_tokens": 272000}, 240000],
        [{"context_tokens": 272000, "max_tokens": 64000}, 240000],
        [{"context_tokens": 10000}, 1],
        [{"context_tokens": 272000, "compact_reserve": 16000}, 256000],
        [{"context_tokens": 10000, "compact_threshold": 9000}, 9000],
    ]);
    for case in each(cases) {
        assert_eq!(
            threshold(case[0].clone()),
            case[1].as_u64().map(|n| n as u32),
            "{case}"
        );
    }
    // A reply that fills the window leaves no room for the prompt.
    for max_tokens in [10000, 10001] {
        let full = json!({"context_tokens": 10000, "max_tokens": max_tokens});
        assert!(failure(profile(full)).report(false).contains("max_tokens"));
    }
}

#[test]
fn the_model_placeholder_is_refused_with_what_to_set() {
    let report = failure(profile(json!({"id": "MODEL"}))).report(false);
    assert!(
        report.contains("set id to the provider's model id"),
        "{report}"
    );
    assert!(report.contains("field `id`"), "{report}");
    assert!(config(profile(json!({"id": "gpt-5"}))).is_ok());
}

#[test]
fn a_claude_profile_caches_for_an_hour_and_offers_its_efforts() {
    let thinking = json!({"thinking": {"type": "adaptive", "display": "summarized"}});
    let cfg = ok(claude(json!({"extra_body": thinking})));
    assert_eq!(cfg.profile.effective_cache_ttl(), Some(CacheTtl::OneHour));
    let ttl = ok(claude(json!({"cache_ttl": "5m"})))
        .profile
        .effective_cache_ttl();
    assert_eq!(ttl, Some(CacheTtl::FiveMinutes));

    // Of another provider's cache only the record knows.
    assert_eq!(ok(json!({})).profile.effective_cache_ttl(), None);
    let stated = ok(json!({"cache_ttl": "1h"})).profile.effective_cache_ttl();
    assert_eq!(stated, Some(CacheTtl::OneHour));
}

#[test]
fn invalid_profile_fields_name_their_error() {
    let extra = |body: Value| json!({"extra_body": body});
    let responses = |body: Value| json!({"wire": "openai_responses", "extra_body": body});
    let rates = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0});
    let cost = |fields: Value| json!({"cost": merged(rates.clone(), fields)});
    let tier = json!({"tokens": 10, "input_usd_per_million": 2.0, "output_usd_per_million": 2.0});
    let above = |fields: Value| json!({"above": merged(tier.clone(), fields)});
    ok(extra(json!({})));
    ok(extra(json!({"provider": {"only": ["x"]}, "metadata": {}})));
    // A shell's limits are its own record's now, not the profile's.
    for field in ["command_output_bytes", "command_timeout_s"] {
        let error = failure(profile(json!({field: 4096})));
        assert_eq!(error.name(), "InvalidConfig", "{field}");
        assert!(error.report(false).contains("unknown field"), "{error}");
    }
    let cases = json!({
        "InvalidExtraBody": [
            extra(json!({"model": "other"})), extra(json!({"messages": []})),
            extra(json!({"stream": false})), extra(json!({"stream_options": {}})),
            extra(json!({"max_tokens": 1})), extra(json!({"tools": []})),
            extra(json!({"reasoning_effort": "low"})), extra(json!({"": 1})),
            extra(json!({"key": "x".repeat(5000)})),
            responses(json!({"input": []})), responses(json!({"reasoning": {}})),
            claude(extra(json!({"system": []}))), claude(extra(json!({"output_config": {}}))),
            claude(extra(json!({"cache_control": {}}))),
        ],
        "InvalidConfig": [
            {"effort": "extreme"}, cost(json!({"unknown": 1})),
            cost(above(json!({"tokens": 0}))), cost(above(json!({"tokens": 1_000_000_001}))),
            cost(above(json!({"tokens": -1}))), cost(above(json!({"tokens": 1.5}))),
            cost(above(json!({"above": {"tokens": 1}}))),
            cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
            {"cost": {"input_usd_per_million": 1.0}},
            {"max_tokens": 0}, {"max_tokens": 4_294_967_296u64},
            {"context_tokens": 0}, {"context_tokens": 1_000_000_001u64},
            {"media": ["audio/wav"]}, {"cache_ttl": "2h"},
            {"efforts": ["low", "low"]},
            {"effort": "max", "efforts": ["low"]},
            {"effort": "low", "efforts": []},
            cost(json!({"input_usd_per_million": -1.0})),
            cost(json!({"cache_read_usd_per_million": -0.1})),
            cost(above(json!({"input_usd_per_million": -1.0}))),
            {"id": ""}, {"media": ["image/png", "image/png"]},
            claude(json!({"max_tokens": null})), claude(json!({"effort": "none"})),
            claude(json!({"efforts": ["minimal"]})),
        ],
        "InvalidCredentialSource": [{"api_key_command": ""}, {"api_key_command": "a\0b"}],
        "InvalidEndpoint": [
            {"endpoint": "ftp://provider.invalid/x"},
            {"endpoint": "https://user@provider.invalid/x"},
        ],
        "InvalidTransport": [{"endpoint": "http://provider.invalid/x"}],
    });
    for (name, fields) in cases.as_object().unwrap() {
        for fields in each(fields.clone()) {
            assert_eq!(error(profile(fields.clone())), name, "{fields}");
        }
    }
    // Each names its field.
    for (name, field, fields) in [
        ("InvalidConfig", "id", json!({"id": ""})),
        ("InvalidConfig", "id", json!({"id": "MODEL"})),
        ("InvalidConfig", "effort", claude(json!({"effort": "none"}))),
        (
            "InvalidConfig",
            "efforts",
            claude(json!({"efforts": ["minimal"]})),
        ),
        (
            "InvalidConfig",
            "efforts",
            json!({"efforts": ["low", "low"]}),
        ),
        (
            "InvalidConfig",
            "efforts",
            json!({"effort": "low", "efforts": ["high"]}),
        ),
        (
            "InvalidExtraBody",
            "extra_body",
            extra(json!({"model": "other"})),
        ),
    ] {
        refused(profile(fields), name, &format!("field `{field}`"));
    }
}

#[test]
fn an_output_cap_is_any_positive_whole_number() {
    let cfg = ok(json!({"max_tokens": 384_000}));
    assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
}

#[test]
fn effort_is_typed_and_optional() {
    for (text, effort) in [
        ("default", Effort::Default),
        ("none", Effort::Disabled),
        ("minimal", Effort::Minimal),
        ("low", Effort::Low),
        ("medium", Effort::Medium),
        ("high", Effort::High),
        ("xhigh", Effort::XHigh),
        ("max", Effort::Max),
    ] {
        assert_eq!(Effort::parse(text), Some(effort));
        let cfg = ok(json!({"effort": text}));
        assert_eq!(cfg.profile.effort, Some(effort));
    }
    assert_eq!(Effort::parse("extreme"), None);
    assert_eq!(ok(json!({})).profile.effort, None);
}

#[test]
fn cost_rates_are_optional() {
    let cost = |cost: Value| ok(json!({"cost": cost})).profile.cost.unwrap();
    let full = cost(json!({
        "input_usd_per_million": 1.0,
        "output_usd_per_million": 2.0,
        "cache_read_usd_per_million": 0.1,
        "cache_write_usd_per_million": 1.0,
    }));
    assert_eq!(full.cache_read_usd_per_million, Some(0.1));
    let minimal = cost(json!({"input_usd_per_million": 0.0, "output_usd_per_million": 0.0}));
    assert_eq!(minimal.cache_write_usd_per_million, None);
    let tiered = cost(json!({
        "input_usd_per_million": 0.1,
        "output_usd_per_million": 0.5,
        "above": {"tokens": 100_000, "input_usd_per_million": 0.5,
            "output_usd_per_million": 2.5, "cache_read_usd_per_million": 0.05},
    }));
    let above = tiered.above.unwrap();
    assert_eq!(above.tokens.0, 100_000);
    assert_eq!(above.cache_read_usd_per_million, Some(0.05));
    assert_eq!(above.cache_write_usd_per_million, None);
}

#[test]
fn a_mount_is_the_models_too_or_private() {
    let cfg = top(json!({
        "mounts": {"z": "skills", "b": "/abs"},
        "private_mounts": {"a": "mine"},
    }))
    .unwrap();
    let mounts = &cfg.profile.mounts;

    assert_eq!(mounts["z"].dir, Path::new("/tmp/skills"));
    assert_eq!(mounts["a"].dir, Path::new("/tmp/mine"));
    assert_eq!(mounts["b"].dir, Path::new("/abs"));
    let private: Vec<_> = mounts.iter().filter(|(_, mount)| mount.private).collect();
    assert_eq!(private.len(), 1);
    assert_eq!(private[0].0, "a");
    assert!(ok(json!({})).profile.mounts.is_empty());

    // A directory and nothing else: a mount has no fields.
    for value in [json!(["dir"]), json!({}), json!({"dir": "x"})] {
        for field in ["mounts", "private_mounts"] {
            assert!(top(json!({field: {"x": value.clone()}})).is_err());
        }
    }

    let both = top(json!({"mounts": {"x": "one"}, "private_mounts": {"x": "two"}}));
    assert_eq!(both.err().unwrap().name(), "DuplicateMount");
    assert!(top(json!({"snippets": ["gone"]})).is_err());
}

#[test]
fn a_tool_pattern_is_a_name_or_a_start_and_a_star() {
    let pattern = |text: &str| ToolPattern::try_from(text.to_owned()).ok();
    for good in ["*", "get_*", "a", "a.b-c_D9", "x*", &"a".repeat(128)] {
        assert!(pattern(good).is_some(), "{good}");
    }
    let long = format!("{}*", "a".repeat(129));
    for bad in ["", "**", "*a", "a*b", "a**", "a b", "a/b", "é", &long] {
        assert!(pattern(bad).is_none(), "{bad}");
    }
    let all = pattern("*").unwrap();
    assert!(all.matches("anything") && all.matches(""));
    let start = pattern("get_*").unwrap();
    assert!(start.matches("get_") && start.matches("get_and_delete"));
    assert!(!start.matches("get") && !start.matches("forget_x"));
    let exact = pattern("get").unwrap();
    assert!(exact.matches("get") && !exact.matches("get_x"));
}

#[test]
fn compaction_policy_is_one_bounded_value_with_opt_in_variants() {
    let defaults = ok(json!({})).profile.compaction;
    assert_eq!(defaults, lh_core::compaction::Policy::default());
    let cfg = ok(
        json!({"compaction": {"tail_tokens": 300, "keep_user_tokens": 50,
        "mask_outputs": true, "summary_model": "smaller"}}),
    );
    assert_eq!(cfg.profile.compaction.tail_tokens, 300);
    assert_eq!(
        cfg.profile.compaction.summary_model.as_deref(),
        Some("smaller")
    );
    for value in [
        json!({"tail_tokens": 1_000_000_001}),
        json!({"keep_user_tokens": 1_000_000_001}),
        json!({"summary_model": ""}),
        json!({"summary_model": "x".repeat(257)}),
    ] {
        refused(
            profile(json!({"compaction": value})),
            "InvalidCompactionPolicy",
            "compaction",
        );
    }
}

#[test]
fn retry_budget_defaults_to_five_minutes_and_has_explicit_bounds() {
    assert_eq!(ok(json!({})).profile.retry_budget_s.0, 300);
    for seconds in [0, 1, 300, 1800] {
        assert_eq!(
            top(json!({"retry_budget_s": seconds}))
                .unwrap()
                .profile
                .retry_budget_s
                .0,
            seconds
        );
    }
    for seconds in [-1, 1801] {
        let source = format!(
            "profiles:\n  a:\n    model: {{id: m, provider: {{endpoint: https://provider.invalid}}}}\n    retry_budget_s: {seconds}\n"
        );
        let error = load(None, source).err().unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(
            error.report(false).contains("whole number in 0..=1800"),
            "{error}"
        );
        assert!(
            error.facts().contains(&lh_core::error::Fact::Line {
                line: 4,
                column: 21
            }),
            "{error}"
        );
    }
}

#[test]
fn unsupported_fields_are_refused_and_never_advertised() {
    let manual = manual();
    for name in ["prompt_cache", "tracing", "colors", "commands"] {
        let mut fields = serde_json::Map::new();
        fields.insert(name.into(), json!(null));
        assert_eq!(
            error(profile(Value::Object(fields))),
            "InvalidConfig",
            "{name}"
        );
        assert!(!manual.contains(&format!("`{name}`")), "{name}");
        assert!(
            !DEFAULT
                .lines()
                .any(|line| line.starts_with(&format!("{name}:"))),
            "{name}"
        );
    }
}

#[test]
fn notify_and_keys_are_root_fields_and_are_checked() {
    let file = |extra: &str| {
        format!(
            "profiles:\n  a: {{model: {{id: m, provider: {{endpoint: https://provider.invalid/x}}}}}}\n{extra}"
        )
    };
    let checked = |extra: &str| {
        let tree = closed::files(&[("/home/config.yaml", &file(extra))]).unwrap();

        crate::check::check(Path::new("/home/config.yaml"), &tree, |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
    };

    let clean = checked("notify: false\nkeys: {ctrl+n: new}\n").unwrap();
    assert_eq!(clean.errors.len(), 0, "{}", clean.report(false));

    // They are the file's root keys, not fields of a profile.
    for name in ["notify", "keys"] {
        let mut fields = serde_json::Map::new();
        fields.insert(name.into(), json!(null));
        refused(profile(Value::Object(fields)), "InvalidConfig", name);
    }

    // A value of the wrong type names the root field it was written under.
    for (extra, field, reason) in [
        ("notify: yes\n", "notify", "expected a boolean"),
        ("notify: [true]\n", "notify", "expected a boolean"),
        ("keys: [ctrl+n]\n", "keys", "expected a map"),
        ("keys: {ctrl+n: [next]}\n", "keys", "expected a string"),
    ] {
        let check = checked(extra).unwrap();
        let report = check.report(false);

        assert_eq!(check.errors.len(), 1, "{extra}");
        assert!(
            report.contains("InvalidConfig")
                && report.contains(reason)
                && report.contains(&format!("field `{field}`")),
            "{report}"
        );
    }
}

#[test]
fn a_value_of_the_wrong_shape_names_the_field_it_was_written_under() {
    for (fields, field) in [
        (json!({"agents": "b"}), "agents"),
        (json!({"shells": "sh"}), "shells"),
        (json!({"mcp": "on"}), "mcp"),
        (json!({"mounts": ["skills"]}), "mounts"),
        (json!({"private_mounts": "mine"}), "private_mounts"),
        (json!({"rules": "rules.md"}), "rules"),
    ] {
        let error = failure(profile(fields));
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{field}");
        assert!(
            (report.contains("a list") || report.contains("a map of keys"))
                && report.contains(&format!("field `{field}`")),
            "{report}"
        );
    }
}

#[test]
fn effort_allowlist_bounds_the_picker_and_overrides() {
    let mut cfg = ok(json!({
        "effort": "low",
        "efforts": ["default", "low", "high"],
    }));
    assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
    cfg.set_effort(Effort::High).unwrap();
    assert_eq!(cfg.effort(), Some(Effort::High));
    let file = cfg.profile.effort;
    assert_eq!(file, Some(Effort::Low), "the file's stays");
    let refused = cfg.set_effort(Effort::Max).unwrap_err();
    assert_eq!(refused.name(), "InvalidEffort");
    let report = refused.report(false);
    assert!(report.contains("efforts: default, low, high"), "{report}");
    assert_eq!(ok(json!({})).efforts(), &Effort::ALL);
    // An empty allowlist offers nothing.
    let mut cfg = ok(json!({"efforts": []}));
    assert!(cfg.efforts().is_empty());
    let refused = cfg.set_effort(Effort::High).unwrap_err();
    assert_eq!(refused.name(), "InvalidEffort");
}

#[test]
fn schema_docs_and_limits_agree_with_shared_constants() {
    use crate::settings::{
        API_KEY_COMMAND_LIMIT, COMPACT_RESERVE_DEFAULT, EXTRA_BODY_LIMIT,
        MAX_RUNNING_AGENTS_DEFAULT, MAX_RUNNING_AGENTS_LIMIT, MCP_TIMEOUT_S, MODEL_ID_LIMIT,
        RETRY_BUDGET_S_DEFAULT, RETRY_BUDGET_S_LIMIT,
    };
    use lh_core::{argv, conversation::TIMEOUT_LIMIT};

    let field = |record: &str, name: &str| {
        crate::schema::RECORDS
            .iter()
            .find(|(record_name, _)| *record_name == record)
            .and_then(|(_, fields)| fields.iter().find(|entry| entry.name == name))
            .expect("schema field")
    };

    let api_key = field("Provider", "api_key_command");
    assert!(
        api_key
            .doc
            .contains(&format!("at most {API_KEY_COMMAND_LIMIT} bytes")),
        "{}",
        api_key.doc
    );

    let reserve = field("Profile", "compact_reserve");
    assert!(
        reserve
            .doc
            .contains(&format!("default {COMPACT_RESERVE_DEFAULT}")),
        "{}",
        reserve.doc
    );

    let max_agents = field("Profile", "max_running_agents");
    assert_eq!(max_agents.takes, format!("1 to {MAX_RUNNING_AGENTS_LIMIT}"));
    assert!(
        max_agents
            .doc
            .contains(&format!("default {MAX_RUNNING_AGENTS_DEFAULT}")),
        "{}",
        max_agents.doc
    );

    let retry = field("Profile", "retry_budget_s");
    assert_eq!(retry.takes, format!("0 to {RETRY_BUDGET_S_LIMIT}"));
    assert!(
        retry
            .doc
            .contains(&format!("default {RETRY_BUDGET_S_DEFAULT} seconds")),
        "{}",
        retry.doc
    );

    let model_id = field("Model", "id");
    assert!(
        model_id
            .doc
            .contains(&format!("1 to {MODEL_ID_LIMIT} bytes")),
        "{}",
        model_id.doc
    );

    let extra_body = field("Model", "extra_body");
    assert!(
        extra_body
            .doc
            .contains(&format!("at most {EXTRA_BODY_LIMIT} bytes")),
        "{}",
        extra_body.doc
    );

    let shells = field("Profile", "shells");
    assert!(
        shells
            .doc
            .contains(&format!("at most {}", argv::SHELL_LIMIT)),
        "{}",
        shells.doc
    );

    let shell_cmd = field("Shell", "command");
    assert!(
        shell_cmd
            .doc
            .contains(&format!("at most {} bytes", argv::LAUNCHER_LIMIT)),
        "{}",
        shell_cmd.doc
    );

    let shell_env = field("Shell", "env");
    assert!(
        shell_env.doc.contains(&format!(
            "at most {} and {} bytes",
            argv::ENV_LIMIT,
            argv::ENV_BYTES_LIMIT
        )),
        "{}",
        shell_env.doc
    );

    let shell_timeout = field("Shell", "timeout_s");
    assert_eq!(shell_timeout.takes, format!("1 to {TIMEOUT_LIMIT}"));
    assert!(
        shell_timeout
            .doc
            .contains(&format!("default {} seconds", argv::SHELL_TIMEOUT_S)),
        "{}",
        shell_timeout.doc
    );

    let shell_output = field("Shell", "output_bytes");
    assert!(
        shell_output
            .doc
            .contains(&format!("default {} bytes", argv::SHELL_OUTPUT_BYTES)),
        "{}",
        shell_output.doc
    );

    let server_timeout = field("Server", "timeout_s");
    assert_eq!(server_timeout.takes, format!("1 to {TIMEOUT_LIMIT}"));
    assert!(
        server_timeout
            .doc
            .contains(&format!("default {MCP_TIMEOUT_S} seconds")),
        "{}",
        server_timeout.doc
    );

    // PROVIDER, MODEL, and PROFILE have disjoint field names so Record::owns is unambiguous.
    for (left, right) in [
        (crate::schema::PROVIDER, crate::schema::MODEL),
        (crate::schema::PROVIDER, crate::schema::PROFILE),
        (crate::schema::MODEL, crate::schema::PROFILE),
    ] {
        for entry in left {
            assert!(
                !right.iter().any(|other| other.name == entry.name),
                "duplicate field `{}`",
                entry.name
            );
        }
    }

    assert_eq!(
        ok(json!({})).profile.compact_reserve.0,
        COMPACT_RESERVE_DEFAULT
    );
    assert_eq!(
        ok(json!({"compact_reserve": 16000}))
            .profile
            .compact_reserve
            .0,
        16000
    );

    ok(json!({"api_key_command": "x".repeat(API_KEY_COMMAND_LIMIT)}));
    refused(
        profile(json!({"api_key_command": "x".repeat(API_KEY_COMMAND_LIMIT + 1)})),
        "InvalidCredentialSource",
        "field `api_key_command`",
    );
}

#[test]
fn validation_errors_locate_exact_field_line_and_with_origin() {
    let parse_files = |files: &[(&str, &str)]| {
        let tree = closed::files(files).unwrap();
        Config::parse(Path::new("/home/config.yaml"), &tree, None, |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
    };

    for (source, name, field, line) in [
        (
            "profiles:\n  a:\n    model:\n      id: MODEL\n      provider:\n        endpoint: https://provider.invalid/x\n",
            "InvalidConfig",
            "id",
            4,
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      max_tokens: 1000\n      provider:\n        endpoint: https://provider.invalid/x\n        wire: anthropic_messages\n    effort: none\n",
            "InvalidConfig",
            "effort",
            9,
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      efforts: [low, low]\n      provider:\n        endpoint: https://provider.invalid/x\n",
            "InvalidConfig",
            "efforts",
            5,
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n        api_key_command: \"\"\n",
            "InvalidCredentialSource",
            "api_key_command",
            7,
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      extra_body:\n        model: other\n      provider:\n        endpoint: https://provider.invalid/x\n",
            "InvalidExtraBody",
            "extra_body",
            6,
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n    mcp:\n      - name: remote\n        server:\n          url: https://mcp.invalid\n          oauth:\n            issuer: https://auth.invalid\n            client_id: \"bad id\"\n",
            "InvalidMcpOAuth",
            "oauth",
            12,
        ),
    ] {
        let error = parse_files(&[("/home/config.yaml", source)]).err().unwrap();
        assert_eq!(error.name(), name, "{error}");
        let report = error.report(false);
        assert!(
            report.contains(&format!("field `{field}`"))
                && report.contains(&format!("line: {line}")),
            "{field} line {line}:\n{report}"
        );
    }

    // A `with:`-supplied invalid value blames the file and line that wrote it.
    let error = parse_files(&[
        (
            "/home/config.yaml",
            "default: sub/a\nsub:\n  include: sub\n  with:\n    bad_effort: none\n",
        ),
        (
            "/home/sub/config.yaml",
            "inputs: [bad_effort]\nprofiles:\n  a:\n    model:\n      id: m\n      max_tokens: 1000\n      provider:\n        endpoint: https://provider.invalid/x\n        wire: anthropic_messages\n    effort: bad_effort\n",
        ),
    ])
    .err()
    .unwrap();
    let report = error.report(false);
    assert_eq!(error.name(), "InvalidConfig", "{report}");
    assert!(
        report.contains("field `effort` of /home/config.yaml") && report.contains("line: 5"),
        "{report}"
    );
}

#[test]
fn prompt_check_errors_name_and_locate_their_config_fields() {
    let source = "profiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid/x}}\n    tool_descriptions: {mcp: mcp.md, agent: agent.md}\n    shells: [{name: sh, shell: {command: [sh, -c], description: sh.md}}]\n";
    let tree = closed::files(&[("/home/config.yaml", source)]).unwrap();
    let bad = "x\0y".to_owned();

    for (prompts, field, line) in [
        (
            Prompts {
                compact: "Summarize.".into(),
                mcp: bad.clone(),
                ..Default::default()
            },
            "tool_descriptions",
            4,
        ),
        (
            Prompts {
                compact: "Summarize.".into(),
                agent: bad.clone(),
                ..Default::default()
            },
            "tool_descriptions",
            4,
        ),
        (
            Prompts {
                compact: "Summarize.".into(),
                shells: [("sh".into(), bad)].into_iter().collect(),
                ..Default::default()
            },
            "shells",
            5,
        ),
    ] {
        let error = Config::parse(Path::new("/home/config.yaml"), &tree, None, |_| {
            Ok(prompts.clone())
        })
        .err()
        .unwrap();
        assert_eq!(error.name(), "InvalidPrompt", "{error}");
        let report = error.report(false);
        assert!(
            report.contains(&format!("field `{field}`"))
                && report.contains(&format!("line: {line}")),
            "{field} line {line}:\n{report}"
        );
    }
}

#[test]
fn show_prints_effective_compact_reserve_and_claude_cache_ttl() {
    let render = |source: &str| {
        let root = Path::new("/home/config.yaml");
        let tree = Tree::load(root, &mut |path| {
            Ok(Source {
                path: path.to_owned(),
                label: "~/config.yaml".into(),
                text: source.into(),
            })
        })
        .unwrap();
        let cfg = Config::parse(root, &tree, None, |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
        .unwrap();
        crate::show::show(&cfg, &tree, |path| {
            path.to_str().unwrap().replacen("/home/", "~/", 1)
        })
        .unwrap()
    };

    let default_claude = render(
        "profiles:\n  a:\n    model:\n      id: claude\n      max_tokens: 1000\n      provider:\n        endpoint: https://provider.invalid/x\n        wire: anthropic_messages\n",
    );
    assert!(
        default_claude.contains("compact_reserve: 32000  # default\n"),
        "{default_claude}"
    );
    assert!(
        default_claude.contains("  cache_ttl: \"1h\"  # default\n"),
        "{default_claude}"
    );

    let overridden = render(
        "profiles:\n  a:\n    model:\n      id: m\n      provider:\n        endpoint: https://provider.invalid/x\n    compact_reserve: 16000\n",
    );
    assert!(
        overridden.contains("compact_reserve: 16000  # config.yaml:7\n"),
        "{overridden}"
    );
}

#[path = "tests/border.rs"]
mod border;
#[path = "tests/closed.rs"]
mod closed;
#[path = "tests/keys.rs"]
mod keys;
#[path = "tests/notify.rs"]
mod notify;
#[path = "tests/shells.rs"]
mod shells;
#[path = "tests/theme.rs"]
mod theme;
