//! The settings as `lh-config` parses them from text, with no file read.
use crate::{
    document::Document,
    layer::*,
    manual::*,
    prompts::{AGENT, INSTRUCTIONS, MCP, Prompts, SHELL},
    settings::Config,
};
use lh_core::{
    color::{Color, Colors},
    error::Result,
    json::Int,
    policy::{Action, Rules, Verdict},
    warming,
    wire::{CacheTtl, Effort, Wire},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The settings in `value`, as the only file at `/tmp/config.yaml`, with
/// the built-in prompts.
fn config(value: Value) -> Result<Config> {
    from_source(
        Path::new("/tmp/config.yaml"),
        None,
        value.to_string().into(),
    )
}
/// The settings in `source`, as the only file at `path`, with `profile`.
fn from_source(path: &Path, profile: Option<&str>, source: Arc<str>) -> Result<Config> {
    let document = Document::new(path.to_owned(), source.to_string(), false)?;
    let prompts = Prompts {
        instructions: INSTRUCTIONS.to_owned(),
        compact: "Summarize.".to_owned(),
        resume: "Go on.".to_owned(),
        shell: SHELL.to_owned(),
        mcp: MCP.to_owned(),
        agent: AGENT.to_owned(),
    };
    Config::parse(path, &[document], profile, |_| Ok(prompts))
}
fn error(value: Value) -> &'static str {
    config(value).err().unwrap().name()
}
/// A file with one profile `a`: a valid endpoint and model plus `fields`.
fn profile(fields: Value) -> Value {
    let mut profile = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
    (profile.as_object_mut().unwrap()).extend(fields.as_object().unwrap().clone());
    json!({"profiles": {"a": profile}})
}

#[test]
fn a_profile_starts_only_known_profiles_and_never_itself() {
    let mut file = profile(json!({"agents": ["b"]}));
    file["profiles"]["b"] = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
    file["default"] = json!("a");
    let cfg = config(file.clone()).unwrap();
    assert_eq!(cfg.profile.agents, ["b"]);
    assert_eq!(cfg.profile.max_running_agents.0, 4);
    // `b` has none of its own, so it takes the file's: `b` starts `b`.
    file["agents"] = json!(["b"]);
    let cycle = config(file.clone()).err().unwrap();
    assert_eq!(cycle.name(), "AgentCycle");
    assert!(cycle.to_string().contains("b -> b"), "{cycle}");
    file["profiles"]["b"]["agents"] = json!(["a"]);
    let cycle = config(file.clone()).err().unwrap().to_string();
    assert!(cycle.contains("a -> b -> a"), "{cycle}");
    file["profiles"]["b"]["agents"] = json!(["c"]);
    assert_eq!(error(file), "UnknownProfile");
}

#[test]
fn a_file_that_sets_no_policy_gets_the_default_which_allows_agent_calls() {
    let cfg = config(profile(json!({}))).unwrap();
    assert_eq!(cfg.file.policy.json(), r#"{"agent": "allow"}"#);
    // A policy the file sets replaces the default's whole.
    let cfg = config(profile(json!({"policy": {"shell": "allow"}}))).unwrap();
    assert_eq!(cfg.file.policy.json(), r#"{"shell": "allow"}"#);
}

#[test]
fn compaction_starts_at_four_fifths_of_what_the_window_leaves() {
    let threshold = |fields: Value| {
        let cfg = config(profile(fields)).unwrap();
        cfg.profile.compact_threshold.map(|n| n.0)
    };
    assert_eq!(threshold(json!({})), None);
    assert_eq!(threshold(json!({"context_tokens": 10000})), Some(8000));
    let capped = json!({"context_tokens": 10000, "max_tokens": 5000});
    assert_eq!(threshold(capped), Some(4000));
    let tiny = json!({"context_tokens": 10000, "max_tokens": 9999});
    assert_eq!(threshold(tiny), Some(1));
    // A reply that fills the window leaves no room for the prompt.
    for max_tokens in [10000, 10001] {
        let full = json!({"context_tokens": 10000, "max_tokens": max_tokens});
        let error = config(profile(full)).err().unwrap();
        assert!(error.report(false).contains("max_tokens"), "{error}");
    }
    let set = json!({"context_tokens": 10000, "compact_threshold": 9000});
    assert_eq!(threshold(set), Some(9000));
}

#[test]
fn the_model_placeholder_is_refused_with_what_to_set() {
    let error = config(profile(json!({"model": "MODEL"}))).err().unwrap();
    let report = error.report(false);
    assert!(
        report.contains("model") && report.contains("model id"),
        "{report}"
    );
    assert!(config(profile(json!({"model": "gpt-5"}))).is_ok());
}

#[test]
fn only_the_file_sets_its_default_its_profiles_and_its_servers() {
    for field in FILE_ONLY {
        let mut file = profile(json!({}));
        file["profiles"]["a"][field] = json!({});
        if field == "default" {
            file["profiles"]["a"][field] = json!("a");
        }
        if field == "cache_warming" {
            file["profiles"]["a"][field] = json!("streaming");
        }
        if field == "include" {
            file["profiles"]["a"][field] = json!([]);
        }
        let error = config(file).err().unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(error.report(false).contains(field), "{error}");
    }
    // The built-in example profiles never apply.
    assert_eq!(error(json!({})), "MissingProfile");
    let error = config(json!({"profiles": {"a": {}}})).err().unwrap();
    assert!(error.report(false).contains("endpoint"), "{error}");
}

#[test]
fn an_empty_effort_allowlist_offers_nothing() {
    let mut cfg = config(profile(json!({"reasoning_efforts": []}))).unwrap();
    assert!(cfg.efforts().is_empty());
    assert_eq!(
        cfg.set_effort(Effort::High).unwrap_err().name(),
        "InvalidEffort"
    );
    assert_eq!(
        error(profile(
            json!({"reasoning_effort": "low", "reasoning_efforts": []})
        )),
        "InvalidConfig"
    );
}

/// A Claude profile with `fields`.
fn claude(fields: Value) -> Value {
    let mut profile = json!({"wire": "anthropic_messages", "max_tokens": 1000});
    let fields = fields.as_object().unwrap().clone();
    profile.as_object_mut().unwrap().extend(fields);
    profile
}
#[test]
fn a_claude_profile_caches_for_an_hour_and_offers_its_efforts() {
    let thinking = json!({"thinking": {"type": "adaptive", "display": "summarized"}});
    let cfg = config(profile(claude(json!({"extra_body": thinking})))).unwrap();
    assert_eq!(cfg.profile.effective_cache_ttl(), Some(CacheTtl::OneHour));
    assert_eq!(cfg.efforts(), &Effort::ANTHROPIC);
    let cfg = config(profile(claude(json!({"cache_ttl": "5m"})))).unwrap();
    assert_eq!(
        cfg.profile.effective_cache_ttl(),
        Some(CacheTtl::FiveMinutes)
    );
    assert_eq!(
        config(profile(json!({})))
            .unwrap()
            .profile
            .effective_cache_ttl(),
        None
    );
}

#[test]
fn prompt_cache_metadata_rejects_unknown_fields_and_out_of_range_seconds() {
    for tier in ["short", "long"] {
        for seconds in [1, 86400] {
            let mut cache = json!({});
            cache[tier] = json!(seconds);
            let cfg = config(profile(json!({"prompt_cache": cache}))).unwrap();
            let cache = cfg.profile.prompt_cache.unwrap();
            assert_eq!(
                if tier == "short" {
                    cache.short
                } else {
                    cache.long
                },
                Some(Int(seconds))
            );
        }
        for bad in [
            json!(0),
            json!(86401),
            json!(-1),
            json!(1.5),
            json!("300"),
            json!(true),
        ] {
            let mut cache = json!({});
            cache[tier] = bad;
            assert_eq!(
                error(profile(json!({"prompt_cache": cache}))),
                "InvalidYaml"
            );
        }
    }
    for cache in [
        json!({"ttl": 300}),
        json!({"Short": 300}),
        json!([]),
        json!(300),
    ] {
        assert_eq!(
            error(profile(json!({"prompt_cache": cache}))),
            "InvalidYaml"
        );
    }
    let mut cfg = config(profile(json!({"prompt_cache": {"short": 300}}))).unwrap();
    cfg.profile.prompt_cache.as_mut().unwrap().short = Some(Int(0));
    let error = cfg.validate().unwrap_err();
    assert_eq!(error.name(), "InvalidConfig");
    assert!(error.report(false).contains("prompt_cache"), "{error}");
}

#[test]
fn prompt_cache_is_both_scoped_and_replaced_as_a_whole() {
    let mut file = profile(json!({}));
    file["prompt_cache"] = json!({"short": 300, "long": 3600});
    let cfg = config(file.clone()).unwrap();
    assert_eq!(
        cfg.profile.prompt_cache,
        Some(PromptCache {
            short: Some(Int(300)),
            long: Some(Int(3600)),
        })
    );
    file["profiles"]["a"]["prompt_cache"] = json!({"short": 900});
    let cfg = config(file.clone()).unwrap();
    assert_eq!(
        cfg.profile.prompt_cache,
        Some(PromptCache {
            short: Some(Int(900)),
            long: None,
        })
    );
    file["profiles"]["a"]["prompt_cache"] = json!({});
    assert_eq!(
        config(file).unwrap().profile.prompt_cache,
        Some(PromptCache::default())
    );
    assert_eq!(
        config(profile(json!({}))).unwrap().profile.prompt_cache,
        None
    );
}

#[test]
fn warming_fields_and_native_values_reach_the_generated_manual() {
    assert_eq!(warming::Mode::accepts(), "`off` or `streaming` or `idle`");
    assert_eq!(scope("cache_warming"), "file");
    assert_eq!(scope("prompt_cache"), "both");
    let manual = manual();
    assert!(manual.contains("| `cache_warming` | `off` or `streaming` or `idle` | file |"));
    assert!(manual.contains(
        "| `prompt_cache` | a map of `short` and `long`, each 1 to 86400 seconds | both |"
    ));
    assert!(manual.contains("## Cache warming"));
    let layer = Layer::default();
    assert!(!layer.sets("cache_warming"));
    assert!(!layer.sets("prompt_cache"));
    let layer = Layer {
        cache_warming: Some(warming::Mode::Idle),
        prompt_cache: Some(PromptCache::default()),
        ..layer
    };
    assert!(layer.sets("cache_warming"));
    assert!(layer.sets("prompt_cache"));
}

#[test]
fn invalid_profile_fields_name_their_error() {
    let extra = |body: Value| json!({"extra_body": body});
    let responses = |body: Value| json!({"wire": "openai_responses", "extra_body": body});
    let cost = |rates: Value| {
        let mut cost = json!({"input_usd_per_million": 1.0, "output_usd_per_million": 1.0});
        cost.as_object_mut()
            .unwrap()
            .extend(rates.as_object().unwrap().clone());
        json!({"cost": cost})
    };
    let above = |fields: Value| {
        let mut above = json!({"tokens": 10, "input_usd_per_million": 2.0,
            "output_usd_per_million": 2.0});
        above
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"above": above})
    };
    config(profile(extra(json!({})))).unwrap();
    let bytes = |n: u32| json!({"command_output_bytes": n});
    assert_eq!(
        config(profile(json!({})))
            .unwrap()
            .profile
            .command_output_bytes
            .0,
        32_768
    );
    for n in [1024, 1_048_576] {
        assert_eq!(
            config(profile(bytes(n)))
                .unwrap()
                .profile
                .command_output_bytes
                .0,
            n
        );
    }
    config(profile(extra(
        json!({"provider": {"only": ["x"]}, "metadata": {}}),
    )))
    .unwrap();
    for (fields, name) in [
        (extra(json!({"model": "other"})), "InvalidExtraBody"),
        (extra(json!({"messages": []})), "InvalidExtraBody"),
        (extra(json!({"stream": false})), "InvalidExtraBody"),
        (extra(json!({"stream_options": {}})), "InvalidExtraBody"),
        (extra(json!({"max_tokens": 1})), "InvalidExtraBody"),
        (extra(json!({"tools": []})), "InvalidExtraBody"),
        (
            extra(json!({"reasoning_effort": "low"})),
            "InvalidExtraBody",
        ),
        (extra(json!({"": 1})), "InvalidExtraBody"),
        (extra(json!({"key": "x".repeat(5000)})), "InvalidExtraBody"),
        (responses(json!({"input": []})), "InvalidExtraBody"),
        (responses(json!({"reasoning": {}})), "InvalidExtraBody"),
        (json!({"reasoning_effort": "extreme"}), "InvalidYaml"),
        (
            json!({"reasoning_efforts": ["low", "low"]}),
            "InvalidConfig",
        ),
        (
            json!({"reasoning_effort": "max", "reasoning_efforts": ["low"]}),
            "InvalidConfig",
        ),
        (
            cost(json!({"input_usd_per_million": -1.0})),
            "InvalidConfig",
        ),
        (
            cost(json!({"cache_read_usd_per_million": -0.1})),
            "InvalidConfig",
        ),
        (cost(json!({"unknown": 1})), "InvalidYaml"),
        (cost(above(json!({"tokens": 0}))), "InvalidYaml"),
        (cost(above(json!({"tokens": 1_000_000_001}))), "InvalidYaml"),
        (cost(above(json!({"tokens": -1}))), "InvalidYaml"),
        (cost(above(json!({"tokens": 1.5}))), "InvalidYaml"),
        (
            cost(above(json!({"input_usd_per_million": -1.0}))),
            "InvalidConfig",
        ),
        (cost(above(json!({"above": {"tokens": 1}}))), "InvalidYaml"),
        (
            cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
            "InvalidYaml",
        ),
        (
            json!({"cost": {"input_usd_per_million": 1.0}}),
            "InvalidYaml",
        ),
        (json!({"api_key_command": ""}), "InvalidCredentialSource"),
        (
            json!({"api_key_command": "a\0b"}),
            "InvalidCredentialSource",
        ),
        (
            json!({"endpoint": "ftp://provider.invalid/x"}),
            "InvalidEndpoint",
        ),
        (
            json!({"endpoint": "http://provider.invalid/x"}),
            "InvalidTransport",
        ),
        (
            json!({"endpoint": "https://user@provider.invalid/x"}),
            "InvalidEndpoint",
        ),
        (json!({"model": ""}), "InvalidConfig"),
        (json!({"max_tokens": 0}), "InvalidYaml"),
        (json!({"max_tokens": 4_294_967_296u64}), "InvalidYaml"),
        (json!({"context_tokens": 0}), "InvalidYaml"),
        (json!({"context_tokens": 1_000_000_001u64}), "InvalidYaml"),
        (json!({"command_output_bytes": 1023}), "InvalidYaml"),
        (json!({"command_output_bytes": 1_048_577}), "InvalidYaml"),
        (json!({"media": ["audio/wav"]}), "InvalidYaml"),
        (
            json!({"media": ["image/png", "image/png"]}),
            "InvalidConfig",
        ),
        (json!({"cache_ttl": "1h"}), "InvalidConfig"),
        (json!({"cache_ttl": "2h"}), "InvalidYaml"),
        (claude(json!({"max_tokens": null})), "InvalidConfig"),
        (claude(json!({"reasoning_effort": "none"})), "InvalidConfig"),
        (
            claude(json!({"reasoning_efforts": ["minimal"]})),
            "InvalidConfig",
        ),
        (claude(extra(json!({"system": []}))), "InvalidExtraBody"),
        (
            claude(extra(json!({"output_config": {}}))),
            "InvalidExtraBody",
        ),
        (
            claude(extra(json!({"cache_control": {}}))),
            "InvalidExtraBody",
        ),
    ] {
        assert_eq!(error(profile(fields.clone())), name, "{fields}");
    }
    // Each names its field.
    for (fields, field) in [
        (json!({"model": ""}), "model"),
        (
            json!({"reasoning_efforts": ["low", "low"]}),
            "reasoning_efforts",
        ),
        (
            json!({"reasoning_effort": "low", "reasoning_efforts": ["high"]}),
            "reasoning_efforts",
        ),
    ] {
        let error = config(profile(fields)).err().unwrap();
        assert!(error.report(false).contains(field), "{error}");
    }
}

#[test]
fn an_output_cap_is_any_positive_whole_number() {
    let cfg = config(profile(json!({"max_tokens": 384_000}))).unwrap();
    assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
    assert_eq!(error(profile(json!({"max_tokens": 0}))), "InvalidYaml");
}

#[test]
fn reasoning_effort_is_typed_and_optional() {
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
        let cfg = config(profile(json!({"reasoning_effort": text}))).unwrap();
        assert_eq!(cfg.profile.reasoning_effort, Some(effort));
    }
    assert_eq!(Effort::parse("extreme"), None);
    assert_eq!(
        config(profile(json!({}))).unwrap().profile.reasoning_effort,
        None
    );
}

#[test]
fn effort_allowlist_bounds_the_picker_and_overrides() {
    let mut cfg = config(profile(json!({
        "reasoning_effort": "low",
        "reasoning_efforts": ["default", "low", "high"],
    })))
    .unwrap();
    assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
    cfg.set_effort(Effort::High).unwrap();
    assert_eq!(cfg.reasoning_effort(), Some(Effort::High));
    assert_eq!(
        cfg.profile.reasoning_effort,
        Some(Effort::Low),
        "the file's stays"
    );
    let refused = cfg.set_effort(Effort::Max).unwrap_err();
    assert_eq!(refused.name(), "InvalidEffort");
    assert!(
        refused
            .report(false)
            .contains("efforts: default, low, high"),
        "{refused}"
    );
    assert_eq!(config(profile(json!({}))).unwrap().efforts(), &Effort::ALL);
}

#[test]
fn cost_rates_are_optional() {
    let cost = |cost: Value| config(profile(json!({"cost": cost}))).unwrap().profile.cost;
    let full = cost(json!({
        "input_usd_per_million": 1.0,
        "output_usd_per_million": 2.0,
        "cache_read_usd_per_million": 0.1,
        "cache_write_usd_per_million": 1.0,
    }));
    assert_eq!(full.unwrap().cache_read_usd_per_million, Some(0.1));
    let minimal = cost(json!({"input_usd_per_million": 0.0, "output_usd_per_million": 0.0}));
    assert_eq!(minimal.unwrap().cache_write_usd_per_million, None);
    let tiered = cost(json!({
        "input_usd_per_million": 0.1,
        "output_usd_per_million": 0.5,
        "above": {"tokens": 100_000, "input_usd_per_million": 0.5,
            "output_usd_per_million": 2.5, "cache_read_usd_per_million": 0.05},
    }));
    let above = tiered.unwrap().above.unwrap();
    assert_eq!(
        (above.tokens.0, above.cache_read_usd_per_million),
        (100_000, Some(0.05))
    );
    assert_eq!(above.cache_write_usd_per_million, None);
}

#[test]
fn notify_defaults_on_and_can_be_turned_off() {
    let notify = |fields: Value| {
        let mut file = profile(json!({}));
        file.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        config(file).unwrap().ui.notify
    };
    assert!(notify(json!({})));
    assert!(!notify(json!({"notify": false})));
    assert!(notify(json!({"notify": true})));
}

#[test]
fn the_default_keys_are_the_built_in_table() {
    let keys = builtin().keys.unwrap_or_default();
    let table: BTreeMap<String, Vec<String>> = lh_core::keys::DEFAULTS
        .iter()
        .map(|(key, actions)| {
            let actions = actions.iter().map(|name| (*name).to_owned()).collect();
            ((*key).to_owned(), actions)
        })
        .collect();
    let keys: BTreeMap<String, Vec<String>> = (keys.into_iter())
        .map(|(key, chain)| (key, chain.names()))
        .collect();
    assert_eq!(keys, table, "config.yaml and keys.rs DEFAULTS agree");
}

#[test]
fn the_file_names_the_commands_and_its_profiles_may_not() {
    let mut file = profile(json!({}));
    file["commands"] = json!({"s": "session", "delete": "remove"});
    let aliases = config(file.clone()).unwrap().ui.commands;
    assert_eq!(aliases.canonical("s"), Some("session"));
    assert_eq!(aliases.canonical("delete"), Some("remove"));
    assert_eq!(aliases.canonical("session"), Some("session"));
    assert_eq!(aliases.canonical("nope"), None);
    // A profile may not rename what the file names, and a refused alias
    // names its own word.
    let mut refused = file.clone();
    refused["profiles"]["a"]["commands"] = json!({"s": "session"});
    let failed = config(refused).err().unwrap();
    assert_eq!(failed.name(), "InvalidConfig");
    assert!(failed.report(false).contains("`commands`"), "{failed}");
    for (alias, command) in [
        ("session", "new"),
        ("s", "nope"),
        ("", "new"),
        ("a b", "new"),
    ] {
        let mut bad = profile(json!({}));
        bad["commands"] = json!({alias: command});
        let failed = config(bad).err().unwrap();
        assert_eq!(failed.name(), "InvalidAlias", "{alias} {command}");
        assert!(failed.report(false).contains(alias), "{failed}");
    }
}

#[test]
fn a_file_key_replaces_only_its_own_actions() {
    let mut file = profile(json!({}));
    file["keys"] = json!({"ctrl+g": [], "ctrl+e": "editor.open", "esc": ["turn.cancel"]});
    let keys = config(file).unwrap().ui.keys;
    let chain = |key: &str| keys.chain(lh_core::keys::Key::parse(key).unwrap()).to_vec();
    let once = |bound| lh_core::keys::Entry {
        bound,
        twice: false,
    };
    assert!(chain("ctrl+g").is_empty());
    assert_eq!(chain("ctrl+e"), [once(lh_core::keys::Bound::EditorOpen)]);
    assert_eq!(chain("esc"), [once(lh_core::keys::Bound::TurnCancel)]);
    assert_eq!(chain("tab").len(), 2, "tab keeps its built-in actions");
}

#[test]
fn a_bad_key_or_action_in_the_file_names_the_field() {
    let mut file = profile(json!({}));
    file["keys"] = json!({"hyper+a": ["app.quit"]});
    assert_eq!(error(file), "InvalidKey");
    let mut file = profile(json!({}));
    file["keys"] = json!({"esc": ["app.nope"]});
    assert_eq!(error(file), "UnknownAction");
    // Keys belong to the file, not to a profile.
    assert_eq!(error(profile(json!({"keys": {}}))), "InvalidConfig");
}

#[test]
fn snippet_entries_resolve_against_the_config_file() {
    let mut file = profile(json!({}));
    file["snippets"] = json!(["snips", "/abs/one.md"]);
    assert_eq!(
        config(file).unwrap().ui.snippets,
        [PathBuf::from("/tmp/snips"), PathBuf::from("/abs/one.md")]
    );
    assert!(config(profile(json!({}))).unwrap().ui.snippets.is_empty());
}

#[test]
fn colors_are_palette_indexes_hex_or_the_terminal_default() {
    let mut file = profile(json!({}));
    file["colors"] = json!({"background": "#0a0B0c", "secondary": 244, "accent": "default"});
    let colors = config(file).unwrap().ui.colors;
    assert_eq!(colors.background, Color::Rgb(10, 11, 12));
    assert_eq!(colors.foreground, Color::Default);
    assert_eq!(colors.secondary, Color::Index(244));
    assert_eq!(colors.accent.pool(), [Color::Default]);
    assert_eq!(
        config(profile(json!({}))).unwrap().ui.colors,
        Colors::default()
    );
    // The accent takes one color or a pool, and a session picks from the
    // pool by its own id.
    let mut file = profile(json!({}));
    file["colors"] = json!({"accent": [9, "#ff0000", "default"]});
    let colors = config(file).unwrap().ui.colors;
    assert_eq!(
        colors.accent.pool(),
        [Color::Index(9), Color::Rgb(255, 0, 0), Color::Default]
    );
    for bad in [
        json!(256),
        json!(-1),
        json!("#12345"),
        json!("#12345g"),
        json!("red"),
        json!([256]),
        json!([1, "red"]),
    ] {
        let mut file = profile(json!({}));
        file["colors"] = json!({ "accent": bad });
        assert_eq!(error(file), "InvalidYaml", "{bad}");
    }
    let mut file = profile(json!({}));
    file["colors"] = json!({"red": 1});
    assert_eq!(error(file), "InvalidYaml");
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
    // Variable names: no digit first, no other characters.
    let env = |text: &str| EnvName::try_from(text.to_owned()).is_ok();
    assert!(env("A") && env("_1") && env("lower_Case9"));
    assert!(!env("") && !env("1A") && !env("A=B") && !env("A B") && !env(&"A".repeat(129)));
}

#[test]
fn a_profile_over_the_file_over_the_default_each_field_whole() {
    let file = json!({
        "default": "b",
        "endpoint": "https://file.invalid/x",
        "model": "file",
        "notify": false,
        "colors": {"accent": 1},
        "profiles": {
            "a": {},
            "b": {"model": "b", "policy": {"mcp": "allow"}, "colors": {"secondary": 2}},
        },
    });
    // Read from text: a `json!` object sorts its keys, which would hide
    // the file's order. `rm.*` comes first, as the file gives it.
    let policy = r#"{"shell": {"rm.*": "deny", "git status": "allow"}}"#;
    let source = file
        .to_string()
        .replacen('{', &format!("{{\"policy\":{policy},"), 1);
    let load =
        |name| from_source(Path::new("/tmp/c.json"), Some(name), source.clone().into()).unwrap();
    let a = load("a");
    assert_eq!(a.profile.endpoint, "https://file.invalid/x");
    assert_eq!(a.profile.model, "file");
    let shell = r#"{"shell": {"rm.*": "deny", "git status": "allow"}}"#;
    assert_eq!(a.file.policy.json(), shell);
    let b = load("b");
    assert_eq!(b.profile.model, "b");
    // A policy a profile sets replaces the file's whole: its shell asks.
    assert_eq!(b.file.policy.json(), r#"{"mcp": "allow"}"#);
    assert!(!b.ui.notify);
    // So does an object: the colors the profile leaves out are the
    // built-in ones, not the file's.
    assert_eq!(b.ui.colors.secondary, Color::Index(2));
    assert_eq!(b.ui.colors.accent, Colors::default().accent);
    assert_eq!(a.ui.colors.accent.pool(), [Color::Index(1)]);
    // The default fills the rest.
    assert_eq!(b.file.command_timeout_s, Int(60));
    assert_eq!(b.profile.command_output_bytes, Int(32_768));
}

#[test]
fn a_single_profile_needs_no_default_and_a_selected_profile_overrides_it() {
    let file = json!({
        "default": "second",
        "profiles": {
            "first": {"endpoint": "https://first.invalid/v1/chat/completions", "model": "one"},
            "second": {"endpoint": "https://second.invalid/v1/chat/completions", "model": "two"},
        },
    });
    let selected = from_source(
        Path::new("/tmp/config.yaml"),
        Some("first"),
        file.to_string().into(),
    )
    .unwrap();
    assert_eq!(selected.name, "first");
    assert_eq!(selected.profiles, vec!["first", "second"]);
    assert_eq!(selected.profile.model, "one");
    let fallback = config(file).unwrap();
    assert_eq!(fallback.name, "second");
    assert_eq!(fallback.profile.model, "two");
    assert_eq!(config(profile(json!({}))).unwrap().name, "a");
}

#[test]
fn without_a_default_the_one_profile_not_hidden_is_picked() {
    let file = |hidden: &[&str]| {
        let mut file = json!({"profiles": {}});
        for name in ["a", "b", "c"] {
            file["profiles"][name] = json!({"endpoint": "https://x.invalid/v1/chat/completions",
                "model": name, "hidden": hidden.contains(&name)});
        }
        file
    };
    let load = |hidden: &[&str], profile: Option<&str>| {
        from_source(
            Path::new("/tmp/config.yaml"),
            profile,
            file(hidden).to_string().into(),
        )
    };
    assert_eq!(load(&["a", "c"], None).unwrap().name, "b");
    assert_eq!(load(&["a", "c"], None).unwrap().profiles, ["b"]);
    // Several to choose from, or none, leave it to the user: the error
    // names them.
    for hidden in [&["a"][..], &["a", "b", "c"]] {
        let error = load(hidden, None).err().unwrap();
        assert_eq!(error.name(), "MissingProfile");
        assert!(error.to_string().contains("a, b, c"), "{error}");
    }
    // Naming one always works: `--profile`, and a default.
    assert_eq!(load(&["a", "b", "c"], Some("c")).unwrap().name, "c");
    let mut named = file(&["a", "b", "c"]);
    named["default"] = json!("b");
    assert_eq!(config(named).unwrap().name, "b");
}

#[test]
fn profile_selection_is_strict() {
    let file = json!({
        "profiles": {
            "one": {"endpoint": "https://one.invalid/v1/chat/completions", "model": "m"},
            "two": {"endpoint": "https://two.invalid/v1/chat/completions", "model": "m"},
        },
    });
    let choose = |profile: Option<&str>| {
        from_source(
            Path::new("/tmp/config.yaml"),
            profile,
            file.to_string().into(),
        )
        .err()
        .unwrap()
        .name()
    };
    assert_eq!(choose(Some("three")), "UnknownProfile");
    let unknown = from_source(Path::new("/c"), Some("three"), file.to_string().into());
    let unknown = unknown.err().unwrap().report(false);
    assert!(unknown.contains("profiles: one, two"), "{unknown}");
    assert_eq!(choose(Some("bad name")), "UnknownProfile");
    assert_eq!(choose(Some("bad\tname")), "InvalidProfile");
    assert_eq!(choose(Some(" name")), "InvalidProfile");
    let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
    assert_eq!(
        error(json!({"profiles": {"bad\tname": one}})),
        "InvalidProfile"
    );
    assert_eq!(
        error(json!({"default": "gone", "profiles": {"one": one}})),
        "UnknownProfile"
    );
    assert_eq!(error(json!({"profiles": {}})), "MissingProfile");
    assert_eq!(
        error(json!({"profiles": {"one": one}, "endpoints": "https://x.invalid/a"})),
        "InvalidYaml"
    );
}

#[test]
fn profile_names_are_readable_labels() {
    let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
    let load = |name: &str| {
        let mut profiles = serde_json::Map::new();
        profiles.insert(name.to_owned(), one.clone());
        from_source(
            Path::new("/tmp/config.yaml"),
            None,
            json!({"profiles": profiles}).to_string().into(),
        )
        .map(|config| config.name)
    };
    for name in [
        "GLM 5.3 Flash",
        "MiMo V2.6 Pro [EXPENSIVE]",
        "Muse Spark 1.3 Contributor",
    ] {
        assert_eq!(load(name).unwrap(), name);
    }
    let long = "x".repeat(65);
    for name in [".hidden", " lead", "trail ", "two\nlines", long.as_str()] {
        assert_eq!(
            load(name).err().unwrap().name(),
            "InvalidProfile",
            "{name:?}"
        );
    }
}

#[test]
fn cache_warming_defaults_to_streaming_and_only_accepts_native_global_modes() {
    assert_eq!(warming::Mode::default(), warming::Mode::Streaming);
    assert_eq!(builtin().cache_warming, Some(warming::Mode::Streaming));
    assert_eq!(
        config(profile(json!({}))).unwrap().file.cache_warming,
        warming::Mode::Streaming
    );
    for mode in warming::Mode::ALL {
        let mut file = profile(json!({}));
        file["cache_warming"] = json!(mode);
        assert_eq!(config(file).unwrap().file.cache_warming, mode);
        let error = config(profile(json!({"cache_warming": mode})))
            .err()
            .unwrap();
        assert_eq!(error.name(), "InvalidConfig");
        assert!(error.report(false).contains("cache_warming"), "{error}");
    }
    for mode in [
        json!("Streaming"),
        json!("on"),
        json!(true),
        json!(0),
        json!({}),
    ] {
        let mut file = profile(json!({}));
        file["cache_warming"] = mode;
        assert_eq!(error(file), "InvalidYaml");
    }
    let mut file = profile(json!({}));
    file["cacheWarming"] = json!("idle");
    assert_eq!(error(file), "InvalidYaml");
    let cfg = from_source(
        Path::new("/tmp/config.yaml"),
        Some("openrouter"),
        DEFAULT.into(),
    )
    .unwrap();
    assert_eq!(cfg.file.cache_warming, warming::Mode::Streaming);
    assert_eq!(cfg.profile.prompt_cache.unwrap().short, Some(Int(3600)));
}

#[test]
fn shared_settings_apply_to_every_profile() {
    let cfg = config(json!({
        "default": "https",
        "profiles": {
            "https": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
            "plain": {"endpoint": "http://127.0.0.1:8080/v1/chat/completions", "model": "m"},
        },
        "allow_http": true,
        "policy": {"shell": {"git status": "allow", "'my tool'": "ask"}},
    }))
    .unwrap();
    assert_eq!(cfg.name, "https");
    assert!(cfg.file.allow_http);
    assert_eq!(
        Rules::verdict(cfg.file.policy.shell.decide("git status")),
        &Verdict::Action(Action::Allow)
    );
    let file = json!({
        "profiles": {
            "a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
            "b": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m"},
        },
    });
    let cfg = from_source(
        Path::new("/tmp/config.yaml"),
        Some("a"),
        file.to_string().into(),
    )
    .unwrap();
    assert_eq!(cfg.profile.api_key_command.as_deref(), Some("printenv KEY"));
}

#[test]
fn a_merge_key_reuses_a_block() {
    // `&name` marks a block, `*name` reuses it whole, `<<` adds fields
    // to a copy: the same rates twice, written once.
    let text = "\
default: b
profiles:
  b: &base
    endpoint: https://provider.invalid/x
    model: m
    cost: &rates
      input_usd_per_million: 1.0
      output_usd_per_million: 2.0
  c:
    <<: *base
    model: n
    cost: *rates
";
    let load = |profile| {
        let source: Arc<str> = text.into();
        from_source(Path::new("/tmp/config.yaml"), Some(profile), source).unwrap()
    };
    let (b, c) = (load("b"), load("c"));
    assert_eq!(b.profile.model, "m");
    assert_eq!(c.profile.model, "n");
    assert!(c.profile.cost.is_some(), "{:?}", c.profile.cost);
}

#[test]
fn a_duplicate_key_and_a_deep_document_fail() {
    let error = from_source(
        Path::new("/tmp/config.yaml"),
        None,
        "default: a\ndefault: b\n".into(),
    )
    .err()
    .unwrap();
    assert_eq!(error.name(), "InvalidYaml");
    let deep = format!("default: {}", "[".repeat(70)) + &"]".repeat(70);
    let error = from_source(Path::new("/tmp/config.yaml"), None, deep.into())
        .err()
        .unwrap();
    assert_eq!(error.name(), "InvalidYaml");
    assert!(error.report(false).contains("depth: 64"), "{error}");
}

/// The page says each field as an entry of its own: its name, what its type
/// takes, the layer that may set it, and its doc comment.
#[test]
fn the_page_says_every_field_and_what_it_takes() {
    let page = man();
    assert!(!page.contains("{{fields}}"), "the marker is not replaced");
    assert!(
        page.contains(".SH \"FIELDS\"\n"),
        "the manual's own heading"
    );
    for field in Layer::FIELDS {
        let entry = format!(
            ".IP \"\\fB{}\\fP\" 2\n.I {} \\(en {}\n.br\n",
            field.name,
            crate::roff::inline(&(field.accepts)()),
            scope(field.name)
        );
        assert!(page.contains(&entry), "{}: {entry}", field.name);
        // Two columns is one fewer than the shortest name, so no name ever
        // shares its line with the phrase under it.
        assert!(
            field.name.len() > 2,
            "{} is too narrow for the indent",
            field.name
        );
    }
    assert!(!page.contains("| ---"), "a table is not a page");
}

/// The manual is built from the fields: each row is a field's own doc
/// comment, and what it takes is its type's, so a field added to `Layer`
/// reaches the manual without a second text to edit.
#[test]
fn the_manual_is_built_from_the_fields_themselves() {
    let manual = manual();
    assert_eq!(MANUAL.matches("{{fields}}").count(), 1);
    assert!(!manual.contains("{{fields}}"), "the marker is not replaced");
    let mut files: Vec<&str> = Vec::new();
    for field in Layer::FIELDS {
        let text = field.doc();
        let takes = (field.accepts)();
        let row = format!(
            "| `{}` | {takes} | {} | {text} |",
            field.name,
            scope(field.name)
        );
        assert!(manual.contains(&row), "{row}");
        assert!(!takes.is_empty(), "{} takes nothing", field.name);
        assert!(!text.is_empty(), "{} has no doc comment", field.name);
        let clean = !text.contains(['|', '"', '\\', '\n']);
        assert!(clean, "{}: {text}", field.name);
        if scope(field.name) == "file" {
            files.push(field.name);
        }
    }
    // The layer the reference names is the one the loader enforces.
    assert_eq!(files, FILE_ONLY.to_vec(), "the file's own fields agree");
    // Every name a field takes comes from the type that reads it.
    let name = |value: Value| value.as_str().expect("a name a file writes").to_owned();
    let mut values: Vec<String> = (Wire::ALL.into_iter())
        .map(|wire| name(json!(wire)))
        .collect();
    values.extend((Effort::ALL.iter()).map(|effort| name(json!(effort))));
    values.extend(
        [CacheTtl::FiveMinutes, CacheTtl::OneHour]
            .into_iter()
            .map(|ttl| name(json!(ttl))),
    );
    values.extend((warming::Mode::ALL.iter()).map(|mode| name(json!(mode))));
    values.extend((lh_core::media::KINDS.iter()).map(|kind| name(json!(kind))));
    values.extend((lh_core::keys::NAMES.iter()).map(|(action, _)| (*action).to_owned()));
    for value in values {
        let quoted = format!("`{value}`");
        assert!(manual.contains(&quoted), "{quoted} is not in the manual");
    }
}
