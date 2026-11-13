//! The settings as `lh-config` parses them from text, with no file read.
use crate::{
    document::Document,
    layer::*,
    manual::*,
    prompts::{AGENT, INSTRUCTIONS, MCP, Prompts, SHELL},
    settings::Config,
};
use lh_core::{
    error::{Error, Result},
    json::Int,
    policy::{Action, Rules, Verdict},
    wire::{CacheTtl, Effort, Wire},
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
    let document = Document::new(path.to_owned(), source.to_owned(), false)?;
    let prompts = Prompts {
        instructions: INSTRUCTIONS.to_owned(),
        compact: "Summarize.".to_owned(),
        shell: SHELL.to_owned(),
        mcp: MCP.to_owned(),
        agent: AGENT.to_owned(),
        mounts: String::new(),
    };
    Config::parse(path, &[document], profile, |_| Ok(prompts))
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
    let base = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
    json!({"profiles": {"a": merged(base, fields)}})
}
/// The settings of a one-profile file with `fields` in the profile.
fn ok(fields: Value) -> Config {
    config(profile(fields)).unwrap()
}
/// The settings of a one-profile file with `fields` at the file's top.
fn top(fields: Value) -> Result<Config> {
    config(merged(profile(json!({})), fields))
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
fn a_profile_starts_only_known_profiles_and_never_itself() {
    let mut file = profile(json!({"agents": ["b"]}));
    file["profiles"]["b"] = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
    file["default"] = json!("a");
    let cfg = config(file.clone()).unwrap();
    assert_eq!(cfg.profile.agents, ["b"]);
    assert_eq!(cfg.profile.max_running_agents.0, 4);
    // `b` has none of its own, so it takes the file's: `b` starts `b`.
    file["agents"] = json!(["b"]);
    let cycle = failure(file.clone());
    assert_eq!(cycle.name(), "AgentCycle");
    assert!(cycle.to_string().contains("b -> b"), "{cycle}");
    file["profiles"]["b"]["agents"] = json!(["a"]);
    let cycle = failure(file.clone()).to_string();
    assert!(cycle.contains("a -> b -> a"), "{cycle}");
    file["profiles"]["b"]["agents"] = json!(["c"]);
    assert_eq!(error(file), "UnknownProfile");
}

#[test]
fn a_file_that_sets_no_policy_gets_the_default_which_allows_agent_calls() {
    assert_eq!(ok(json!({})).file.policy.json(), r#"{"agent": "allow"}"#);
    // A policy the file sets replaces the default's whole.
    let cfg = ok(json!({"policy": {"shell": "allow"}}));
    assert_eq!(cfg.file.policy.json(), r#"{"shell": "allow"}"#);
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
    let report = failure(profile(json!({"model": "MODEL"}))).report(false);
    assert!(report.contains("model id"), "{report}");
    assert!(config(profile(json!({"model": "gpt-5"}))).is_ok());
}

#[test]
fn only_the_file_sets_its_default_its_profiles_and_its_servers() {
    for field in FILE_ONLY {
        let mut file = profile(json!({}));
        file["profiles"]["a"][field] = match field {
            "default" => json!("a"),
            "include" => json!([]),
            _ => json!({}),
        };
        refused(file, "InvalidConfig", field);
    }
    // The built-in example profiles never apply.
    assert_eq!(error(json!({})), "MissingProfile");
    refused(json!({"profiles": {"a": {}}}), "InvalidConfig", "endpoint");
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
    assert_eq!(ok(json!({})).profile.effective_cache_ttl(), None);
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
    assert_eq!(ok(json!({})).profile.command_output_bytes.0, 32_768);
    for n in [1024, 1_048_576] {
        let cfg = ok(json!({"command_output_bytes": n}));
        assert_eq!(cfg.profile.command_output_bytes.0, n);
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
        "InvalidYaml": [
            {"reasoning_effort": "extreme"}, cost(json!({"unknown": 1})),
            cost(above(json!({"tokens": 0}))), cost(above(json!({"tokens": 1_000_000_001}))),
            cost(above(json!({"tokens": -1}))), cost(above(json!({"tokens": 1.5}))),
            cost(above(json!({"above": {"tokens": 1}}))),
            cost(json!({"above": {"tokens": 1, "input_usd_per_million": 1.0}})),
            {"cost": {"input_usd_per_million": 1.0}},
            {"max_tokens": 0}, {"max_tokens": 4_294_967_296u64},
            {"context_tokens": 0}, {"context_tokens": 1_000_000_001u64},
            {"command_output_bytes": 1023}, {"command_output_bytes": 1_048_577},
            {"media": ["audio/wav"]}, {"cache_ttl": "2h"},
        ],
        "InvalidConfig": [
            {"reasoning_efforts": ["low", "low"]},
            {"reasoning_effort": "max", "reasoning_efforts": ["low"]},
            {"reasoning_effort": "low", "reasoning_efforts": []},
            cost(json!({"input_usd_per_million": -1.0})),
            cost(json!({"cache_read_usd_per_million": -0.1})),
            cost(above(json!({"input_usd_per_million": -1.0}))),
            {"model": ""}, {"media": ["image/png", "image/png"]}, {"cache_ttl": "1h"},
            claude(json!({"max_tokens": null})), claude(json!({"reasoning_effort": "none"})),
            claude(json!({"reasoning_efforts": ["minimal"]})),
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
    for (field, fields) in [
        ("model", json!({"model": ""})),
        (
            "reasoning_efforts",
            json!({"reasoning_efforts": ["low", "low"]}),
        ),
        (
            "reasoning_efforts",
            json!({"reasoning_effort": "low", "reasoning_efforts": ["high"]}),
        ),
    ] {
        refused(profile(fields), "InvalidConfig", field);
    }
}

#[test]
fn an_output_cap_is_any_positive_whole_number() {
    let cfg = ok(json!({"max_tokens": 384_000}));
    assert_eq!(cfg.profile.max_tokens, Some(Int(384_000)));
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
        let cfg = ok(json!({"reasoning_effort": text}));
        assert_eq!(cfg.profile.reasoning_effort, Some(effort));
    }
    assert_eq!(Effort::parse("extreme"), None);
    assert_eq!(ok(json!({})).profile.reasoning_effort, None);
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
fn mounts_resolve_and_modes_are_strict() {
    use crate::layer::ModelAccess;
    let cfg = top(json!({"mounts": {"z": "skills", "a": {"dir": "mine", "model": "none"}, "b": {"dir": "/abs"}}})).unwrap();
    assert_eq!(cfg.file.mounts["z"].dir, Path::new("/tmp/skills"));
    assert_eq!(cfg.file.mounts["a"].dir, Path::new("/tmp/mine"));
    assert_eq!(cfg.file.mounts["a"].model, ModelAccess::None);
    assert_eq!(cfg.file.mounts["b"].model, ModelAccess::Read);
    assert_eq!(cfg.file.mounts["z"].model, ModelAccess::Read);
    assert!(ok(json!({})).file.mounts.is_empty());
    for value in [
        json!(42),
        json!(["dir"]),
        json!({}),
        json!({"dir": "x", "model": "write"}),
        json!({"dir": "x", "model": null}),
        json!({"dir": "x", "other": true}),
    ] {
        assert!(top(json!({"mounts": {"x": value}})).is_err());
    }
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
fn a_profile_over_the_file_over_the_default_each_field_whole() {
    let file = json!({
        "default": "b",
        "endpoint": "https://file.invalid/x",
        "model": "file",
        "profiles": {
            "a": {},
            "b": {"model": "b", "policy": {"mcp": "allow"}},
        },
    });
    // Read from text: a `json!` object sorts its keys, which would hide
    // the file's order. `rm.*` comes first, as the file gives it.
    let policy = r#"{"shell": {"rm.*": "deny", "git status": "allow"}}"#;
    let head = format!("{{\"policy\":{policy},");
    let source = file.to_string().replacen('{', &head, 1);
    let load = |name| from_source(Path::new("/tmp/c.json"), Some(name), &source).unwrap();
    let a = load("a");
    assert_eq!(a.profile.endpoint, "https://file.invalid/x");
    assert_eq!(a.profile.model, "file");
    assert_eq!(a.file.policy.json(), policy);
    let b = load("b");
    assert_eq!(b.profile.model, "b");
    // A policy a profile sets replaces the file's whole: its shell asks.
    assert_eq!(b.file.policy.json(), r#"{"mcp": "allow"}"#);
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
    let selected = load(Some("first"), &file).unwrap();
    assert_eq!(selected.name, "first");
    assert_eq!(selected.profiles, vec!["first", "second"]);
    assert_eq!(selected.profile.model, "one");
    let fallback = config(file).unwrap();
    assert_eq!(fallback.name, "second");
    assert_eq!(fallback.profile.model, "two");
    assert_eq!(ok(json!({})).name, "a");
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
    let one = load(None, file(&["a", "c"])).unwrap();
    assert_eq!((one.name, one.profiles), ("b".into(), vec!["b".into()]));
    // Several to choose from, or none, leave it to the user: the error
    // names them.
    for hidden in [&["a"][..], &["a", "b", "c"]] {
        let error = load(None, file(hidden)).err().unwrap();
        assert_eq!(error.name(), "MissingProfile");
        assert!(error.to_string().contains("a, b, c"), "{error}");
    }
    // Naming one always works: `--profile`, and a default.
    assert_eq!(load(Some("c"), file(&["a", "b", "c"])).unwrap().name, "c");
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
    let choose = |profile| load(Some(profile), &file).err().unwrap().name();
    assert_eq!(choose("three"), "UnknownProfile");
    let unknown = from_source(Path::new("/c"), Some("three"), &file.to_string());
    let unknown = unknown.err().unwrap().report(false);
    assert!(unknown.contains("profiles: one, two"), "{unknown}");
    assert_eq!(choose("bad name"), "UnknownProfile");
    assert_eq!(choose("bad\tname"), "InvalidProfile");
    assert_eq!(choose(" name"), "InvalidProfile");
    let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
    let files = json!([
        ["InvalidProfile", {"profiles": {"bad\tname": one}}],
        ["UnknownProfile", {"default": "gone", "profiles": {"one": one}}],
        ["MissingProfile", {"profiles": {}}],
        ["InvalidYaml", {"profiles": {"one": one}, "endpoints": "https://x.invalid/a"}],
    ]);
    for case in each(files) {
        assert_eq!(error(case[1].clone()), case[0], "{case}");
    }
}

#[test]
fn profile_names_are_readable_labels() {
    let one = json!({"endpoint": "https://x.invalid/a", "model": "m"});
    let load = |name: &str| config(json!({"profiles": {name: one}})).map(|config| config.name);
    for name in [
        "GLM 5.3 Flash",
        "MiMo V2.6 Pro [EXPENSIVE]",
        "Muse Spark 1.3 Contributor",
    ] {
        assert_eq!(load(name).unwrap(), name);
    }
    let long = "x".repeat(65);
    for name in [".hidden", " lead", "trail ", "two\nlines", long.as_str()] {
        let error = load(name).err().unwrap();
        assert_eq!(error.name(), "InvalidProfile", "{name:?}");
    }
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
    let verdict = Rules::verdict(cfg.file.policy.shell.decide("git status"));
    assert_eq!(verdict, &Verdict::Action(Action::Allow));
    let file = json!({
        "profiles": {
            "a": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m", "api_key_command": "printenv KEY"},
            "b": {"endpoint": "https://provider.invalid/v1/chat/completions", "model": "m"},
        },
    });
    let cfg = load(Some("a"), file).unwrap();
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
    let c = load(Some("c"), text).unwrap();
    assert_eq!(load(Some("b"), text).unwrap().profile.model, "m");
    assert_eq!(c.profile.model, "n");
    assert!(c.profile.cost.is_some(), "{:?}", c.profile.cost);
}

#[test]
fn a_duplicate_key_and_a_deep_document_fail() {
    let error = load(None, "default: a\ndefault: b\n").err().unwrap();
    assert_eq!(error.name(), "InvalidYaml");
    let deep = format!("default: {}", "[".repeat(70)) + &"]".repeat(70);
    let error = load(None, deep).err().unwrap();
    assert_eq!(error.name(), "InvalidYaml");
    assert!(error.report(false).contains("depth: 64"), "{error}");
}

/// The page says each field as an entry of its own: its name, what its type
/// takes, the layer that may set it, and its doc comment.
#[test]
fn the_page_says_every_field_and_what_it_takes() {
    let page = man();
    assert!(!page.contains("{{fields}}"), "the marker is not replaced");
    assert!(page.contains(".SH \"FIELDS\"\n"), "the manual's heading");
    for field in Layer::FIELDS {
        let (name, accepts) = (field.name, crate::roff::inline(&(field.accepts)()));
        let scope = scope(name);
        let entry = format!(".IP \"\\fB{name}\\fP\" 2\n.I {accepts} \\(en {scope}\n.br\n");
        assert!(page.contains(&entry), "{name}: {entry}");
        // Two columns is one fewer than the shortest name, so no name ever
        // shares its line with the phrase under it.
        assert!(name.len() > 2, "{name} is too narrow for the indent");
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
        let (text, takes, name) = (field.doc(), (field.accepts)(), field.name);
        let row = format!("| `{name}` | {takes} | {} | {text} |", scope(name));
        assert!(manual.contains(&row), "{row}");
        assert!(!takes.is_empty(), "{name} takes nothing");
        assert!(!text.is_empty(), "{name} has no doc comment");
        assert!(!text.contains(['|', '"', '\\', '\n']), "{name}: {text}");
        if scope(name) == "file" {
            files.push(name);
        }
    }
    // The layer the reference names is the one the loader enforces.
    assert_eq!(files, FILE_ONLY.to_vec(), "the file's own fields agree");
    // Every name a field takes comes from the type that reads it.
    let mut values: Vec<Value> = Wire::ALL.iter().map(|wire| json!(wire)).collect();
    values.extend(Effort::ALL.iter().map(|effort| json!(effort)));
    values.extend([json!(CacheTtl::FiveMinutes), json!(CacheTtl::OneHour)]);
    values.extend(lh_core::media::KINDS.iter().map(|kind| json!(kind)));
    for value in values {
        let quoted = format!("`{}`", value.as_str().expect("a name a file writes"));
        assert!(manual.contains(&quoted), "{quoted} is not in the manual");
    }
}

/// A server may set the deadline a call that names no `timeout` gets, and an
/// old file without one still parses.
#[test]
fn a_server_may_set_the_deadline_a_call_that_names_none_gets() {
    let server = |fields: Value| {
        let mut server = json!({"command": ["/bin/cat"]});
        server
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"mcp_servers": {"fake": server}})
    };
    let cfg = top(server(json!({"timeout_s": 5}))).unwrap();
    assert_eq!(
        cfg.file.mcp_servers["fake"]
            .timeout_s
            .map(|timeout| timeout.0),
        Some(5)
    );
    // Without one, the file's own deadline decides, and an old file parses.
    let cfg = top(server(json!({}))).unwrap();
    assert_eq!(cfg.file.mcp_servers["fake"].timeout_s, None);
    // A deadline of zero is not a deadline.
    assert!(top(server(json!({"timeout_s": 0}))).is_err());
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
    assert_eq!(ok(json!({})).file.retry_budget_s, 300);
    for seconds in [0, 1, 300, 1800] {
        assert_eq!(
            top(json!({"retry_budget_s": seconds}))
                .unwrap()
                .file
                .retry_budget_s,
            seconds
        );
    }
    for seconds in [-1, 1801] {
        refused(
            merged(profile(json!({})), json!({"retry_budget_s": seconds})),
            "InvalidYaml",
            "retry_budget_s",
        );
    }
}

#[test]
fn unsupported_fields_are_refused_and_never_advertised() {
    let manual = manual();
    for name in [
        "cache_warming",
        "prompt_cache",
        "notify",
        "tracing",
        "colors",
        "keys",
        "commands",
    ] {
        let mut fields = serde_json::Map::new();
        fields.insert(name.into(), json!(null));
        assert_eq!(
            error(profile(Value::Object(fields))),
            "InvalidYaml",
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
fn effort_allowlist_bounds_the_picker_and_overrides() {
    let mut cfg = ok(json!({
        "reasoning_effort": "low",
        "reasoning_efforts": ["default", "low", "high"],
    }));
    assert_eq!(cfg.efforts(), &[Effort::Default, Effort::Low, Effort::High]);
    cfg.set_effort(Effort::High).unwrap();
    assert_eq!(cfg.reasoning_effort(), Some(Effort::High));
    let file = cfg.profile.reasoning_effort;
    assert_eq!(file, Some(Effort::Low), "the file's stays");
    let refused = cfg.set_effort(Effort::Max).unwrap_err();
    assert_eq!(refused.name(), "InvalidEffort");
    let report = refused.report(false);
    assert!(report.contains("efforts: default, low, high"), "{report}");
    assert_eq!(ok(json!({})).efforts(), &Effort::ALL);
    // An empty allowlist offers nothing.
    let mut cfg = ok(json!({"reasoning_efforts": []}));
    assert!(cfg.efforts().is_empty());
    let refused = cfg.set_effort(Effort::High).unwrap_err();
    assert_eq!(refused.name(), "InvalidEffort");
}
