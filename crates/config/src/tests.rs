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
    Config::parse(path, &tree, profile, None, |_| Ok(prompts.clone()))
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
    let threshold = |fields: Value| ok(fields).profile.compact_threshold.map(Int::get);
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
        "InvalidEffort": [
            {"default_effort": "max", "efforts": ["low"]},
            {"default_effort": "low", "efforts": []},
        ],
        "InvalidConfig": [
            {"effort": ["extreme"]}, cost(json!({"unknown": 1})),
            cost(above(json!({"tokens": 0}))), cost(above(json!({"tokens": 1_000_000_001}))),
            cost(above(json!({"tokens": -1}))), cost(above(json!({"tokens": 1.5}))),
            cost(above(json!({"above": {"tokens": 1}}))),
            cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
            {"cost": {"input_usd_per_million": 1.0}},
            {"max_tokens": 0}, {"max_tokens": 4_294_967_296u64},
            {"context_tokens": 0}, {"context_tokens": 1_000_000_001u64},
            {"media": ["audio/wav"]}, {"cache_ttl": "2h"},
            {"efforts": ["low", "low"]},
            cost(json!({"input_usd_per_million": -1.0})),
            cost(json!({"cache_read_usd_per_million": -0.1})),
            cost(above(json!({"input_usd_per_million": -1.0}))),
            {"id": ""}, {"media": ["image/png", "image/png"]},
            claude(json!({"max_tokens": null})),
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
        (
            "InvalidEffort",
            "default_effort",
            claude(json!({"default_effort": "none"})),
        ),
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
    assert_eq!(cfg.profile.max_tokens, Int::new(384_000));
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
        let listed = ok(json!({"effort": [text]}));
        assert_eq!(listed.profile.effort, Some(effort));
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
    assert_eq!(above.tokens.get(), 100_000);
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
    assert_eq!(ok(json!({})).profile.retry_budget_s.get(), 300);
    for seconds in [0, 1, 300, 1800] {
        assert_eq!(
            top(json!({"retry_budget_s": seconds}))
                .unwrap()
                .profile
                .retry_budget_s
                .get(),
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
fn the_manual_says_nothing_warms_a_session_on_its_own() {
    // Where the paragraph wraps is the manual's business: read it as one line.
    let manual = manual().split_whitespace().collect::<Vec<_>>().join(" ");

    // `lh config help` and the man page carry this paragraph, and it is where
    // a reader looks for what a cache costs: warming is only what a person
    // asks for, and no setting makes a session warm itself.
    assert!(manual.contains("is the only warm there is"), "{manual}");
    assert!(manual.contains("There is no automatic warming"), "{manual}");
    assert!(manual.contains("no setting turns it on"), "{manual}");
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
fn root_keys_are_the_ones_lh_reads_or_a_namespace_a_name_reaches() {
    let checked = |files: &[(&str, &str)]| {
        let tree = closed::files(files).unwrap();

        crate::check::check(Path::new("/home/config.yaml"), &tree, |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
        .unwrap()
    };
    let profile =
        "profiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid/x}}\n";
    let clean = |extra: &str| {
        let source = format!("{profile}{extra}");
        let check = checked(&[("/home/config.yaml", &source)]);
        assert_eq!(check.errors.len(), 0, "{extra}: {}", check.report(false));
    };

    // A namespace a name reaches, by an entry or as a whole.
    clean("servers: {slack: {command: [mcp-slack]}}\n");
    clean("themes: {night: {code: green}}\ntheme: themes/night\n");
    // A map nothing names is a namespace too: an anchor source is one, and
    // a record nothing reads cannot be told from it.
    clean("base: &base {rules: [r.md]}\n");
    clean("not_a_key: {whatever: 1}\n");
    let source = format!("{profile}crew: {{include: crew.yaml}}\n");
    let crew = checked(&[
        ("/home/config.yaml", &source),
        ("/home/crew.yaml", "profiles: {}\n"),
    ]);
    assert_eq!(crew.errors.len(), 0, "{}", crew.report(false));

    // A root key off by a letter lh reads, and a value where entries belong.
    for (extra, reason) in [
        ("profile:\n  - oops\n", "did you mean `profiles`"),
        ("profile: {a: {}}\n", "did you mean `profiles`"),
        ("modles: {m: {id: x}}\n", "did you mean `models`"),
        ("mounts: [skills]\n", "unknown root key"),
    ] {
        let source = format!("{profile}{extra}");
        let check = checked(&[("/home/config.yaml", &source)]);
        let report = check.report(false);

        assert_eq!(check.errors.len(), 1, "{extra}: {report}");
        assert!(
            report.contains("InvalidKey") && report.contains(reason),
            "{extra}: {report}"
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
fn a_role_prefers_efforts_and_the_model_carries_the_one_it_takes() {
    // The first effort the model offers wins; one the model lacks is skipped
    // rather than refused, which is what makes a role valid against any model.
    let cfg = ok(json!({
        "effort": ["xhigh", "medium", "low"],
        "efforts": ["low", "medium", "high"],
    }));
    assert_eq!(cfg.profile.effort, Some(Effort::Medium));
    assert_eq!(cfg.effort(), Some(Effort::Medium));
    assert_eq!(cfg.efforts(), &[Effort::Low, Effort::Medium, Effort::High]);

    // A model that offers nothing a role prefers keeps its own effort.
    let cfg = ok(json!({
        "effort": ["max"],
        "default_effort": "low",
        "efforts": ["low", "high"],
    }));
    assert_eq!(cfg.profile.effort, Some(Effort::Low));
    // A role with no preference takes the model's.
    assert_eq!(
        ok(json!({"default_effort": "high"})).profile.effort,
        Some(Effort::High)
    );
    // A model's own effort is what the wire must take, and is refused if not.
    refused(
        profile(json!({
            "default_effort": "minimal",
            "wire": "anthropic_messages",
            "max_tokens": 1000,
        })),
        "InvalidEffort",
        "field `default_effort`",
    );
    // A preference names each effort once.
    refused(
        profile(json!({"effort": ["low", "low"]})),
        "InvalidConfig",
        "an effort is named once",
    );
    // A model carries the threshold and the role keeps the reserve.
    let cfg = ok(json!({
        "compact_threshold": 32000,
        "compact_reserve": 8000,
        "context_tokens": 100000,
    }));
    assert_eq!(cfg.profile.compact_threshold, Int::new(32000));
    let cfg = ok(json!({"context_tokens": 100000, "compact_reserve": 8000}));
    assert_eq!(cfg.profile.compact_threshold, Int::new(92000));
    // A profile that still writes the threshold is told where it moved.
    let stale = json!({"profiles": {"a": {
        "model": {"id": "m", "provider": {"endpoint": "https://provider.invalid/x"}},
        "compact_threshold": 32000,
    }}});
    let error = config(stale).err().unwrap();
    assert_eq!(error.name(), "InvalidConfig");
    assert!(
        error
            .report(false)
            .contains("write `compact_threshold` under `model`"),
        "{error}"
    );
}

#[test]
fn a_profile_takes_the_model_the_default_names() {
    let file = |body: &str| {
        let tree = closed::files(&[("/home/config.yaml", body)]).unwrap();
        let prompts = Prompts {
            instructions: INSTRUCTIONS.to_owned(),
            compact: "Summarize.".to_owned(),
            ..Default::default()
        };

        Config::parse(Path::new("/home/config.yaml"), &tree, None, None, |_| {
            Ok(prompts.clone())
        })
    };
    // A role names no model: the default's is the one it runs on.
    let cfg = file(
        "default: {profile: governor, model: models/small}\n\
         models:\n  small: {id: small-id, provider: {endpoint: https://provider.invalid/x}, default_effort: low}\n\
         profiles:\n  governor: {effort: [high, low]}\n",
    )
    .unwrap();
    assert_eq!(cfg.name, "governor");
    assert_eq!(cfg.profile.id, "small-id");
    // The role's preference is weighed against what the model offers.
    assert_eq!(cfg.profile.effort, Some(Effort::High));

    // A preference the model offers nothing of leaves the model's own.
    let cfg = file(
        "default: {profile: governor, model: models/small}\n\
         models:\n  small: {id: small-id, efforts: [low], default_effort: low, provider: {endpoint: https://provider.invalid/x}}\n\
         profiles:\n  governor: {effort: [max]}\n",
    )
    .unwrap();
    assert_eq!(cfg.profile.effort, Some(Effort::Low));

    // A role's own pin wins over the default's.
    let cfg = file(
        "default: {profile: governor, model: models/small}\n\
         models:\n  small: {id: small-id, provider: {endpoint: https://provider.invalid/x}}\n\
         profiles:\n  governor: {model: {id: pinned, provider: {endpoint: https://provider.invalid/x}}}\n",
    )
    .unwrap();
    assert_eq!(cfg.profile.id, "pinned");

    // Neither: the file says which of the two to write.
    let error = file(
        "models:\n  small: {id: small-id, provider: {endpoint: https://provider.invalid/x}}\n\
         profiles:\n  governor: {}\n",
    )
    .err()
    .unwrap();
    assert_eq!(error.name(), "InvalidConfig");
    assert!(error.report(false).contains("names no model"), "{error}");

    // The default's record is closed, like any other.
    let error = file(
        "default: {profile: governor, modle: small}\n\
         profiles:\n  governor: {model: {id: m, provider: {endpoint: https://provider.invalid/x}}}\n",
    )
    .err()
    .unwrap();
    assert!(
        error
            .report(false)
            .contains("allowed fields: profile, model"),
        "{error}"
    );

    // A plain name still names the profile alone.
    let cfg = file(
        "default: governor\n\
         profiles:\n  governor: {model: {id: m, provider: {endpoint: https://provider.invalid/x}}}\n",
    )
    .unwrap();
    assert_eq!(cfg.name, "governor");
}

#[test]
fn a_model_named_for_one_run_replaces_the_profiles() {
    let source = "models:\n  small: {id: small-id, provider: {endpoint: https://provider.invalid/small}, context_tokens: 100000, efforts: [low], default_effort: low}\n  big: {id: big-id, provider: {endpoint: https://provider.invalid/big}, context_tokens: 200000, efforts: [low, high], default_effort: high, compact_threshold: 1234, cost: {input_usd_per_million: 3.0, output_usd_per_million: 4.0}}\nprofiles:\n  role: {model: models/small}\n";
    let tree = closed::files(&[("/home/config.yaml", source)]).unwrap();
    let prompts = Prompts {
        instructions: INSTRUCTIONS.to_owned(),
        compact: "Summarize.".to_owned(),
        ..Default::default()
    };
    let parse = |model: Option<&str>| {
        Config::parse(
            Path::new("/home/config.yaml"),
            &tree,
            Some("role"),
            model,
            |_| Ok(prompts.clone()),
        )
    };
    // As written, the role runs the model it names.
    let plain = parse(None).unwrap();
    assert_eq!(plain.profile.id, "small-id");
    assert_eq!(plain.profile.endpoint, "https://provider.invalid/small");
    assert_eq!(plain.profile.compact_threshold, Int::new(68000));

    // Named for one run, the other model's whole record is the one it runs
    // on: provider, window, threshold, efforts and rates.
    let paired = parse(Some("big")).unwrap();
    assert_eq!(paired.profile.id, "big-id");
    assert_eq!(paired.profile.endpoint, "https://provider.invalid/big");
    assert_eq!(paired.profile.context_tokens, Int::new(200000));
    assert_eq!(paired.profile.compact_threshold, Int::new(1234));
    assert_eq!(
        paired.profile.efforts,
        Some(vec![Effort::Low, Effort::High])
    );
    assert_eq!(paired.profile.effort, Some(Effort::High));
    let rates = paired.profile.rates("big-id").unwrap();
    assert_eq!(rates.input_usd_per_million, 3.0);
    assert!(paired.profile.rates("small-id").is_none());

    // The whole name the file writes, and the key under `models`, are one.
    let qualified = parse(Some("models/big")).unwrap();
    assert_eq!(qualified.profile.id, paired.profile.id);
    assert_eq!(qualified.profile.endpoint, paired.profile.endpoint);
}

#[test]
fn a_model_named_for_one_run_is_refused_by_name() {
    let source = "models:\n  small: {id: small-id, provider: {endpoint: https://provider.invalid/x}}\nprofiles:\n  role: {model: models/small}\n";
    let tree = closed::files(&[("/home/config.yaml", source)]).unwrap();
    let prompts = Prompts {
        instructions: INSTRUCTIONS.to_owned(),
        compact: "Summarize.".to_owned(),
        ..Default::default()
    };
    let unknown = |model: &'static str| {
        Config::parse(
            Path::new("/home/config.yaml"),
            &tree,
            Some("role"),
            Some(model),
            |_| Ok(prompts.clone()),
        )
        .err()
        .unwrap()
    };
    let error = unknown("nope");
    assert_eq!(error.name(), "UnknownModel");
    let report = error.report(false);
    assert!(report.contains("names no model of this file"), "{report}");
    assert!(report.contains("models: small"), "{report}");

    // A file with no models at all says so, and names none.
    let tree = closed::files(&[(
        "/home/config.yaml",
        "profiles:\n  role: {model: {id: m, provider: {endpoint: https://provider.invalid/x}}}\n",
    )])
    .unwrap();
    let error = Config::parse(
        Path::new("/home/config.yaml"),
        &tree,
        Some("role"),
        Some("nope"),
        |_| Ok(prompts.clone()),
    )
    .err()
    .unwrap();
    assert_eq!(error.name(), "UnknownModel");
    assert!(error.report(false).contains("holds no `models`"), "{error}");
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
fn provider_static_headers_are_bounded_and_cannot_replace_wire_headers() {
    let cfg = ok(json!({"headers": {"x-cmd-zdr": "1"}}));
    assert_eq!(
        cfg.profile.headers.get("x-cmd-zdr").map(String::as_str),
        Some("1")
    );
    for headers in [
        json!({"Host": "elsewhere.invalid"}),
        json!({"content-type": "text/plain"}),
        json!({"Authorization": "Bearer synthetic"}),
        json!({"x-api-key": "synthetic"}),
        json!({"originator": "other"}),
        json!({"x-cmd-zdr": "1", "X-Cmd-Zdr": "1"}),
        json!({"x-cmd-zdr": "bad\r\nheader"}),
        json!({"x-cmd-zdr": "x".repeat(8193)}),
    ] {
        refused(
            profile(json!({"headers": headers})),
            "InvalidProviderHeaders",
            "headers",
        );
    }
    let many: serde_json::Map<_, _> = (0..33).map(|n| (format!("X-{n}"), json!("x"))).collect();
    refused(
        profile(json!({"headers": many})),
        "InvalidProviderHeaders",
        "headers",
    );
}

#[test]
fn schema_docs_and_limits_agree_with_shared_constants() {
    use crate::settings::{
        API_KEY_COMMAND_LIMIT, COMPACT_RESERVE_DEFAULT, EXTRA_BODY_LIMIT,
        MAX_RUNNING_AGENTS_DEFAULT, MAX_RUNNING_AGENTS_LIMIT, MCP_TIMEOUT_S, MODEL_ID_LIMIT,
        RETRY_BUDGET_S_DEFAULT, RETRY_BUDGET_S_LIMIT,
    };
    use lh_core::{
        argv::{
            ENV_BYTES_LIMIT, ENV_LIMIT, LAUNCHER_LIMIT, SHELL_LIMIT, SHELL_OUTPUT_BYTES,
            SHELL_TIMEOUT_S,
        },
        conversation::TIMEOUT_LIMIT,
    };

    let timeout = Some(format!("1 to {TIMEOUT_LIMIT}"));
    for (field, text, takes) in [
        (
            "Provider.api_key_command",
            format!("at most {API_KEY_COMMAND_LIMIT} bytes"),
            None,
        ),
        (
            "Profile.compact_reserve",
            format!("default {COMPACT_RESERVE_DEFAULT}"),
            None,
        ),
        (
            "Profile.max_running_agents",
            format!("default {MAX_RUNNING_AGENTS_DEFAULT}"),
            Some(format!("1 to {MAX_RUNNING_AGENTS_LIMIT}")),
        ),
        (
            "Profile.retry_budget_s",
            format!("default {RETRY_BUDGET_S_DEFAULT} seconds"),
            Some(format!("0 to {RETRY_BUDGET_S_LIMIT}")),
        ),
        ("Model.id", format!("1 to {MODEL_ID_LIMIT} bytes"), None),
        (
            "Model.extra_body",
            format!("at most {EXTRA_BODY_LIMIT} bytes"),
            None,
        ),
        ("Profile.shells", format!("at most {SHELL_LIMIT}"), None),
        (
            "Shell.command",
            format!("at most {LAUNCHER_LIMIT} bytes"),
            None,
        ),
        (
            "Shell.env",
            format!("at most {ENV_LIMIT} and {ENV_BYTES_LIMIT} bytes"),
            None,
        ),
        (
            "Shell.timeout_s",
            format!("default {SHELL_TIMEOUT_S} seconds"),
            Some(format!("0 to {TIMEOUT_LIMIT}")),
        ),
        (
            "Shell.max_timeout_s",
            format!("default {TIMEOUT_LIMIT} seconds"),
            Some(format!("0 to {TIMEOUT_LIMIT}")),
        ),
        (
            "Shell.output_bytes",
            format!("default {SHELL_OUTPUT_BYTES} bytes"),
            None,
        ),
        (
            "Server.timeout_s",
            format!("default {MCP_TIMEOUT_S} seconds"),
            timeout,
        ),
    ] {
        let (record, name) = field.split_once('.').unwrap();
        let entry = crate::schema::RECORDS
            .iter()
            .find(|(record_name, _)| *record_name == record)
            .and_then(|(_, fields)| fields.iter().find(|entry| entry.name == name))
            .expect("schema field");
        assert!(entry.doc.contains(&text), "{field}: {}", entry.doc);
        if let Some(takes) = takes {
            assert_eq!(entry.takes, takes, "{field}");
        }
    }

    // PROVIDER, MODEL, and PROFILE have disjoint field names so Record::owns is
    // unambiguous, bar `billing`: an endpoint and one model on it both say how
    // they charge, and `Record::wrote` sends an error to whichever wrote it.
    const SHARED: [&str; 1] = ["billing"];
    for (left, right) in [
        (crate::schema::PROVIDER, crate::schema::MODEL),
        (crate::schema::PROVIDER, crate::schema::PROFILE),
        (crate::schema::MODEL, crate::schema::PROFILE),
    ] {
        for entry in left {
            if SHARED.contains(&entry.name) {
                continue;
            }
            assert!(
                !right.iter().any(|other| other.name == entry.name),
                "duplicate field `{}`",
                entry.name
            );
        }
    }

    assert_eq!(
        ok(json!({})).profile.compact_reserve.get(),
        COMPACT_RESERVE_DEFAULT
    );
    assert_eq!(
        ok(json!({"compact_reserve": 16000}))
            .profile
            .compact_reserve
            .get(),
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
        Config::parse(Path::new("/home/config.yaml"), &tree, None, None, |_| {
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
            "profiles:\n  a:\n    model:\n      id: m\n      max_tokens: 1000\n      default_effort: none\n      provider:\n        endpoint: https://provider.invalid/x\n        wire: anthropic_messages\n",
            "InvalidEffort",
            "default_effort",
            6,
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
            "default: sub/a\nsub:\n  include: sub\n  with:\n    bad_effort: extreme\n",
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
    // The value is the root file's line, where `with` wrote it.
    assert!(
        report.contains("field `effort`")
            && report.contains("path: /home/config.yaml")
            && report.contains("line: 5"),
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
        let error = Config::parse(Path::new("/home/config.yaml"), &tree, None, None, |_| {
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
        let cfg = Config::parse(root, &tree, None, None, |_| {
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

#[test]
fn provider_dialect_auto_detects_accepts_explicit_and_rejects_mismatched_wires() {
    use lh_core::model::Dialect;

    // Known HTTPS endpoints auto-detect their dialect.
    let gemini = ok(json!({
        "endpoint": "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    }));
    assert_eq!(gemini.profile.dialect, Dialect::Gemini);
    assert_eq!(
        crate::settings::frame(&gemini, &[]).dialect,
        Dialect::Gemini
    );

    let chatgpt = ok(json!({
        "wire": "openai_responses",
        "endpoint": "https://chatgpt.com/backend-api/codex/responses"
    }));
    assert_eq!(chatgpt.profile.dialect, Dialect::ChatGpt);

    // Plain HTTP loopback defaults to Standard unless dialect is explicitly set.
    let local_default = ok(json!({"endpoint": "http://127.0.0.1:8080/v1/chat/completions"}));
    assert_eq!(local_default.profile.dialect, Dialect::Standard);
    let local_gemini = ok(json!({
        "endpoint": "http://127.0.0.1:8080/v1/chat/completions",
        "dialect": "gemini"
    }));
    assert_eq!(local_gemini.profile.dialect, Dialect::Gemini);

    // Mismatched wire + dialect pairs are rejected at config validation.
    refused(
        profile(json!({
            "wire": "anthropic_messages",
            "max_tokens": 1000,
            "dialect": "gemini"
        })),
        "InvalidConfig",
        "dialect",
    );
    refused(
        profile(json!({
            "wire": "chat_completions",
            "dialect": "chatgpt"
        })),
        "InvalidConfig",
        "dialect",
    );
    refused(
        profile(json!({
            "wire": "openai_responses",
            "dialect": "opencode"
        })),
        "InvalidConfig",
        "dialect",
    );
}

mod agents;
#[path = "tests/billing.rs"]
mod billing;
#[path = "tests/border.rs"]
mod border;
#[path = "tests/closed.rs"]
mod closed;
mod inputs;
#[path = "tests/keys.rs"]
mod keys;
#[path = "tests/limits.rs"]
mod limits;
#[path = "tests/notify.rs"]
mod notify;
#[path = "tests/shells.rs"]
mod shells;
#[path = "tests/theme.rs"]
mod theme;
#[path = "tests/zoom.rs"]
mod zoom;
