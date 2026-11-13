
use super::*;
use lh_config::layer::PromptCache;
use lh_config::settings::frame;
use lh_core::{
    json::Int,
    warming,
    wire::{CacheTtl, Wire},
};
use lh_testkit::{TempDir, tempdir};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A config from `source` as the loader reads it, holding no include.
fn from_source(path: &Path, profile: Option<&str>, source: Arc<str>) -> Result<Config> {
    let document = parsed(path.to_owned(), source.to_string(), false)?;
    Config::parse(path, profile, &[document])
}
fn config(value: Value) -> Result<Config> {
    from_source(
        Path::new("/tmp/config.yaml"),
        None,
        value.to_string().into(),
    )
}
/// A profile on Anthropic's wire with `fields`.
fn claude(fields: Value) -> Value {
    let mut profile = json!({"wire": "anthropic_messages", "max_tokens": 1000});
    profile
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    profile
}
fn error(value: Value) -> &'static str {
    config(value).err().unwrap().name()
}
/// A file with one profile `a`: a valid endpoint and model plus `fields`.
fn profile(fields: Value) -> Value {
    let mut profile = json!({"endpoint": "https://provider.invalid/x", "model": "m"});
    profile
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    json!({"profiles": {"a": profile}})
}
/// A temporary directory and its `config.yaml`, holding `file` unless null.
fn dir(file: &Value) -> (TempDir, PathBuf) {
    let tmp = tempdir();
    let path = tmp.path().join("config.yaml");
    if !file.is_null() {
        put(&path, file);
    }
    (tmp, path)
}
fn put(path: &Path, text: impl ToString) {
    std::fs::write(path, text.to_string()).unwrap();
}
/// Asserts `result` failed as `name`, its report holding `text`.
fn fails<T>(result: Result<T>, name: &str, text: &str) -> Error {
    let error = result.err().unwrap();
    let report = error.report(false);
    assert_eq!(error.name(), name, "{report}");
    assert!(report.contains(text), "{report}");
    error
}
fn prompts(p: &mut Prompts) -> [&mut String; 5] {
    [
        &mut p.instructions,
        &mut p.compact,
        &mut p.shell,
        &mut p.mcp,
        &mut p.agent,
    ]
}

#[test]
fn prompt_fields_join_their_files_and_unset_ones_are_built_in() {
    let mut file = profile(json!({"rules": ["a.md", "b.md", "a.md"]}));
    file["compact"] = json!(["b.md"]);
    file["tool_descriptions"] = json!({"mcp": "a.md"});
    let (tmp, path) = dir(&file);
    put(&tmp.path().join("a.md"), "one\n");
    put(&tmp.path().join("b.md"), "two");
    let cfg = Config::load(&path, None).unwrap();
    assert_eq!(cfg.prompts.instructions, "one\ntwoone\n");
    assert_eq!(cfg.prompts.compact, "two");
    assert_eq!(cfg.prompts.mcp, "one\n");
    // A tool the field leaves out keeps its built-in description, as
    // does a prompt no field names.
    assert_eq!(cfg.prompts.shell, SHELL);
    std::fs::remove_file(tmp.path().join("b.md")).unwrap();
    fails(Config::load(&path, None), "FileNotFound", "field `rules`");
    // Unset, every prompt is built in; a profile sets its own.
    let mut cfg = config(profile(json!({}))).unwrap();
    let built = [INSTRUCTIONS, COMPACT, SHELL, MCP, AGENT];
    assert_eq!(prompts(&mut cfg.prompts).map(|p| p.clone()), built);
    let cfg = config(profile(json!({"rules": []}))).unwrap();
    assert_eq!(cfg.prompts.instructions, "");
    fails(
        config(profile(json!({"compact": []}))),
        "InvalidPrompt",
        "compact",
    );
    let other = profile(json!({"tool_descriptions": {"other": "a.md"}}));
    assert_eq!(error(other), "InvalidYaml");
}

#[test]
fn rules_are_a_profiles_own_and_never_the_files() {
    let (tmp, path) = dir(&Value::Null);
    put(&tmp.path().join("own.md"), "own\n");
    let body = "\x20 a:\n\
                      \x20\x20\x20 endpoint: 'https://p.invalid/x'\n\
                      \x20\x20\x20 model: m\n\
                      \x20\x20\x20 rules: [own.md]\n";
    put(&path, format!("profiles:\n{body}"));
    let cfg = Config::load(&path, Some("a")).unwrap();
    assert_eq!(cfg.prompts.instructions, "own\n");
    let shown = Config::show(&path, Some("a")).unwrap();
    assert!(shown.contains("own.md\"]  # profile"), "{shown}");
    // A file-level list would be a default no model wrote.
    put(&path, format!("rules: [own.md]\nprofiles:\n{body}"));
    fails(Config::load(&path, Some("a")), "InvalidConfig", "`rules`");
}

#[test]
fn launch_model_override_does_not_rebind_configured_rates_or_cache_lifetimes() {
    let mut cfg = config(profile(json!({
        "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0},
        "prompt_cache": {"short": 900}
    })))
    .unwrap();
    cfg.variables = Arc::new(Variables::new(Vec::new()));
    let configured = frame(&cfg, &[]);
    cfg.profile.model = "different-model".into();
    let requested = frame(&cfg, &[]);
    assert_eq!(requested.model, "different-model");
    assert!(cfg.profile.rates(&requested.model).is_none());
    assert_eq!(cfg.profile.prompt_cache_lifetime(&requested), None);
    assert!(cfg.profile.cost.is_some(), "keep the UI's price preference");
    for restored in [cfg.clone()] {
        let profile = &restored.profile;
        assert_eq!(profile.model, "different-model");
        assert!(profile.rates(&requested.model).is_none());
        assert_eq!(profile.prompt_cache_lifetime(&requested), None);
        let rates = profile.rates(&configured.model).unwrap();
        assert_eq!(rates.input_usd_per_million, 1.0);
        assert_eq!(rates.output_usd_per_million, 2.0);
        assert_eq!(profile.prompt_cache_lifetime(&configured), Some(900));
        assert!(profile.cost.is_some());
    }
}

#[test]
fn show_is_a_config_that_loads_and_names_where_each_value_comes_from() {
    let mut file = profile(json!({"policy": {"shell": {"ls": "allow"}}, "cost": null}));
    file["policy"] = json!({"shell": "deny"});
    file["notify"] = json!(false);
    file["keys"] = json!({"ctrl+d": []});
    file["default"] = json!("a");
    let (tmp, path) = dir(&file);
    let shown = Config::show(&path, None).unwrap();
    assert!(shown.starts_with("# profile \"a\" of "), "{shown}");
    for line in [
        "\ndefault: \"a\"  # selected\n",
        "\nprofiles:\n  \"a\":\n",
        "\n    model: \"m\"  # profile\n",
        "\n    policy: {\"shell\": {\"ls\": \"allow\"}}  # profile\n",
        "\n    notify: false  # file\n",
        // A null is unset, so the default applies and says so.
        "\n    command_timeout_s: 60  # default\n",
        "\n    shell: \"printf '%s\\\\n' env -C \\\"$PWD\\\" bash -c\"  # default\n",
    ] {
        assert!(shown.contains(line), "{line}{shown}");
    }
    // Every key, the file's over the built-in ones.
    let keys = shown
        .lines()
        .find(|line| line.starts_with("keys: "))
        .unwrap();
    assert!(
        keys.contains("\"ctrl+d\":[]") && keys.contains("\"esc\":["),
        "{keys}"
    );
    assert!(keys.ends_with("  # file"), "{keys}");
    assert!(!shown.contains("cost:"), "{shown}");
    assert!(!shown.contains("rules:"), "the built-in one: {shown}");
    // What it prints is a config that loads as the same settings.
    let copy = tmp.path().join("shown.yaml");
    put(&copy, &shown);
    let cfg = Config::load(&path, None).unwrap();
    let again = Config::load(&copy, None).unwrap();
    assert!(frame(&again, &[]) == frame(&cfg, &[]));
    assert_eq!(again.file.policy.json(), cfg.file.policy.json());
    assert!(!again.ui.notify);
    fails(
        Config::show(&path, Some("b")),
        "UnknownProfile",
        "profiles: a",
    );
    // Without a default, two profiles pick none, as `run` does.
    file["default"] = Value::Null;
    file["profiles"]["b"] = profile(json!({}))["profiles"]["a"].clone();
    put(&path, &file);
    fails(Config::show(&path, None), "MissingProfile", "");
    fails(Config::load(&path, None), "MissingProfile", "");
}

#[test]
fn show_keeps_delegated_profiles_shared_settings_and_original_path_bases() {
    let tmp = tempdir();
    let source = tmp.path().join("original");
    let included = source.join("shared");
    let exported = tmp.path().join("exported");
    std::fs::create_dir_all(&included).unwrap();
    std::fs::create_dir(&exported).unwrap();
    let path = source.join("config.yaml");
    put(&included.join("child.md"), "child instructions");
    put(
        &included.join("base.yaml"),
        json!({
            "endpoint": "https://provider.invalid/x",
            "command_timeout_s": 17,
            "notify": false,
            "policy": {"shell": "deny"},
            "ca_file": "roots.pem",
            "mcp_servers": {"files": {
                "command": ["./helpers/mcp", "--stdio"],
                "timeout_s": 9

            }},
            "profiles": {
                "parent": {
                    "model": "parent-model", "agents": ["child"],
                    "command_timeout_s": 11, "notify": true,
                    "policy": {"shell": {"ls": "allow", ".*": "ask"}}
                },
                "child": {
                    "model": "child-model", "agents": ["grandchild"],
                    "shell": "printf '%s\\n' ./child",
                    "rules": ["child.md"], "mcp": ["files"]
                },
                "grandchild": {"model": "grandchild-model", "agents": []},
                "empty": {},
                "nulls": {"model": null},
                "unused": {"model": "MODEL", "rules": ["missing.md"], "hidden": true}
            }
        }),
    );
    put(
        &path,
        json!({"include": ["shared/base.yaml"], "default": "parent"}),
    );
    let shown = Config::show(&path, None).unwrap();
    for part in [
        "\n  \"unused\":\n",
        "missing.md",
        "\n  \"empty\": {}\n",
        "\n  \"nulls\": {}\n",
    ] {
        assert!(shown.contains(part), "{part}{shown}");
    }
    assert!(!shown.contains("include:"), "{shown}");
    let copy = exported.join("config.yaml");
    put(&copy, shown);
    for name in ["parent", "child", "grandchild"] {
        let original = Config::load(&path, Some(name)).unwrap();
        let again = Config::load(&copy, Some(name)).unwrap();
        assert_eq!(again.name, name);
        assert_eq!(again.profiles, original.profiles, "{name}");
        assert!(frame(&original, &[]) == frame(&again, &[]), "{name}");
        let (a, o) = (&again.profile, &original.profile);
        assert_eq!((&a.agents, &a.shell), (&o.agents, &o.shell), "{name}");
        let (a, o) = (&again.file, &original.file);
        assert_eq!(a.command_timeout_s, o.command_timeout_s, "{name}");
        assert_eq!(again.ui.notify, original.ui.notify, "{name}");
        assert_eq!(a.policy.json(), o.policy.json(), "{name}");
        assert_eq!(a.ca_file, o.ca_file, "{name}");
        assert_eq!(again.prompts, original.prompts, "{name}");
        let server = &a.mcp_servers["files"];
        let lh_config::layer::McpTransport::Stdio(command) = &server.transport else {
            panic!("stdio fixture");
        };
        assert_eq!(command.program, included.join("helpers/mcp"));
        assert_eq!(command.args, ["--stdio"]);
        // An exported file keeps the deadline the server sets.
        assert_eq!(server.timeout_s.map(|own| own.0), Some(9), "{name}");
    }
    let child = Config::load(&path, Some("child")).unwrap();
    assert_eq!(child.file.command_timeout_s.0, 17);
    assert!(!child.ui.notify);
    assert_eq!(child.profile.shell, "printf '%s\\n' ./child");
    assert_eq!(Config::load(&copy, None).unwrap().name, "parent");
}

#[test]
fn show_does_not_resurrect_profiles_or_fields_replaced_by_a_newer_map() {
    let (tmp, path) = dir(&json!({
        "include": ["shared.yaml"],
        "profiles": {"a": {"endpoint": "https://provider.invalid/x", "model": "current"}}
    }));
    put(
        &tmp.path().join("shared.yaml"),
        json!({"profiles": {
            "a": {"model": "obsolete", "rules": ["missing.md"], "agents": ["old"]},
            "old": {"model": "obsolete"}
        }}),
    );
    let shown = Config::show(&path, None).unwrap();
    for part in ["obsolete", "missing.md", "\n  \"old\":"] {
        assert!(!shown.contains(part), "{part}{shown}");
    }
    let copy = tmp.path().join("shown.yaml");
    put(&copy, shown);
    let again = Config::load(&copy, None).unwrap();
    assert_eq!(again.profile.model, "current");
    assert!(again.profile.agents.is_empty());
    assert_eq!(again.prompts.instructions, INSTRUCTIONS);
}

#[test]
fn a_removed_setting_is_refused_at_its_line_and_no_file_changes() {
    let (tmp, path) = dir(&Value::Null);
    let shared = tmp.path().join("shared.yaml");
    let body = "profiles:\n  a:\n    endpoint: https://p.invalid/x\n    model: m\n";
    for (file, include, key, line, at) in [
        (format!("{body}retry_max: 4\n"), "", "retry_max", 5, &path),
        (
            format!("{body}    command_descriptions: true\n"),
            "",
            "command_descriptions",
            5,
            &path,
        ),
        (
            format!("include: [shared.yaml]\n{body}"),
            "idle_timeout_s: 120\n",
            "idle_timeout_s",
            1,
            &shared,
        ),
    ] {
        put(&path, &file);
        put(&shared, include);
        let field = format!("field `{key}` of {}", crate::error::home(at));
        let error = fails(Config::load(&path, None), "RemovedSetting", &field);
        let report = error.report(false);
        assert!(report.contains("\n  fix: delete this line"), "{report}");
        assert!(report.contains(&format!("\n  {line} | ")), "{report}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), include);
    }
}

#[test]
fn the_default_is_a_config_and_init_writes_it_alone() {
    let tmp = tempdir();
    let path = tmp.path().join("lh/config.yaml");
    let read = |path: &Path| std::fs::read_to_string(path).unwrap();
    assert!(init(&path, false).unwrap());
    assert_eq!(std::fs::read_dir(tmp.path().join("lh")).unwrap().count(), 1);
    let cfg = Config::load(&path, None).unwrap();
    assert_eq!(cfg.name, "claude");
    assert_eq!(cfg.profiles, ["chatgpt", "claude", "openrouter"]);
    assert_eq!(cfg.prompts.instructions, INSTRUCTIONS);
    assert_eq!(cfg.profile.shell, lh_config::layer::SHELL);
    Config::load(&path, Some("openrouter")).unwrap();
    // ChatGPT ships without a model: the placeholder is refused.
    let error = Config::load(&path, Some("chatgpt")).err().unwrap();
    assert!(error.report(false).contains("model id"), "{error}");
    // The same file again is kept.
    assert!(!init(&path, false).unwrap());
    // A changed one is kept unless forced, and then saved once.
    put(&path, "mine");
    fails(init(&path, false), "PathAlreadyExists", "");
    assert!(init(&path, true).unwrap());
    assert_eq!(read(&tmp.path().join("lh/config.yaml.old")), "mine");
    assert_eq!(read(&path), DEFAULT);
    put(&path, "again");
    fails(init(&path, true), "PathAlreadyExists", "config.yaml.old");
    assert_eq!(read(&path), "again");
}

#[test]
fn a_forced_init_that_fails_keeps_the_old_config_and_a_retry_saves_it() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempdir();
    let (dir, path) = (tmp.path().join("lh"), tmp.path().join("lh/config.yaml"));
    init(&path, false).unwrap();
    put(&path, "{\"default\": \"mine\"}\n");
    // The config's directory takes no new file: saving the config fails
    // before it is touched.
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(&dir, mode(0o500)).unwrap();
    let failed = init(&path, true);
    std::fs::set_permissions(&dir, mode(0o700)).unwrap();
    assert!(failed.is_err());
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    assert_eq!(read("config.yaml"), "{\"default\": \"mine\"}\n");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    // A retry finishes, and the old config is saved.
    assert!(init(&path, true).unwrap());
    assert_eq!(read("config.yaml.old"), "{\"default\": \"mine\"}\n");
    Config::load(&path, None).unwrap();
}

#[test]
fn only_a_profile_is_hidden() {
    let mut file = profile(json!({"hidden": true}));
    let (_tmp, path) = dir(&file);
    let show = Config::show(&path, Some("a")).unwrap();
    assert!(show.contains("\n    hidden: true  # profile\n"), "{show}");
    file["hidden"] = json!(false);
    put(&path, &file);
    fails(Config::load(&path, None), "InvalidConfig", "hidden");
    fails(Config::names(&path), "InvalidConfig", "hidden");
    fails(Config::file(&path), "InvalidConfig", "hidden");
    // Null is no value: the profile is offered.
    put(&path, profile(json!({"hidden": null})));
    assert_eq!(Config::names(&path).unwrap(), ["a"]);
}

#[test]
fn cache_warming_file_reads_and_show_report_the_global_default_and_overrides() {
    let (_tmp, path) = dir(&Value::Null);
    for mode in [None, Some(warming::Mode::Off), Some(warming::Mode::Idle)] {
        let mut file = profile(json!({}));
        if let Some(mode) = mode {
            file["cache_warming"] = json!(mode);
        }
        put(&path, &file);
        let expected = mode.unwrap_or_default();
        assert_eq!(Config::file(&path).unwrap().cache_warming, expected);
        let source = if mode.is_some() { "file" } else { "default" };
        let line = format!("\ncache_warming: {}  # {source}\n", json!(expected));
        let shown = Config::show(&path, None).unwrap();
        assert!(shown.contains(&line), "{line}{shown}");
    }
}

#[test]
fn explicit_cache_metadata_selects_only_the_recorded_tier_on_every_wire() {
    for wire in Wire::ALL {
        for (cache, short, long) in [
            (json!({"short": 900, "long": 7200}), Some(900), Some(7200)),
            (json!({"short": 900}), Some(900), None),
            (json!({"long": 7200}), None, Some(7200)),
            (json!({}), None, None),
        ] {
            let cfg = config(profile(json!({
                "endpoint": "https://api.anthropic.com/v1/messages",
                "wire": wire, "max_tokens": 10, "prompt_cache": cache,
            })))
            .unwrap();
            let mut frame = frame(&cfg, &[]);
            for (ttl, expected) in [
                (None, short),
                (Some(CacheTtl::FiveMinutes), short),
                (Some(CacheTtl::OneHour), long),
            ] {
                frame.cache_ttl = ttl;
                let before = frame.clone();
                assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
                assert_eq!(frame, before);
            }
            frame.model = "another-model".into();
            assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), None);
        }
    }
}

#[test]
fn built_in_cache_lifetimes_follow_the_frame_not_profile_edits() {
    let endpoint = json!({"endpoint": "https://api.anthropic.com/v1/messages"});
    let mut cfg = config(profile(claude(endpoint))).unwrap();
    let mut frame = frame(&cfg, &[]);
    assert_eq!(frame.cache_ttl, Some(CacheTtl::OneHour));
    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
    cfg.profile.endpoint = "https://gateway.invalid/messages".into();
    cfg.profile.wire = Wire::ChatCompletions;
    cfg.profile.model = "a-new-model".into();
    cfg.profile.cache_ttl = Some(CacheTtl::FiveMinutes);
    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(3600));
    frame.cache_ttl = Some(CacheTtl::FiveMinutes);
    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
    frame.cache_ttl = None;
    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(300));
    cfg.profile.prompt_cache = Some(PromptCache {
        short: Some(Int(42)),
        long: None,
    });
    // An effective-model override does not change the metadata's identity.
    assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(42));
    // Reconfiguring the source model really does name a different model,
    // so its explicit block suppresses fallback for the original frame.
    let fields = json!({"model": "a-new-model", "prompt_cache": {"short": 42}});
    let reconfigured = config(profile(claude(fields))).unwrap();
    assert_eq!(reconfigured.profile.prompt_cache_lifetime(&frame), None);
}

#[test]
fn built_in_cache_lifetimes_require_direct_https_anthropic_messages() {
    let cfg = config(profile(claude(json!({})))).unwrap();
    let mut frame = frame(&cfg, &[]);
    for (endpoint, expected) in [
        ("https://api.anthropic.com/v1/messages", Some(3600)),
        ("https://api.anthropic.com:443/v1/messages", Some(3600)),
        ("https://API.ANTHROPIC.COM/v1/messages", Some(3600)),
        ("http://api.anthropic.com/v1/messages", None),
        ("https://api.anthropic.com:8443/v1/messages", None),
        ("https://api.us.anthropic.com/v1/messages", None),
        (
            "https://api.anthropic.com.gateway.invalid/v1/messages",
            None,
        ),
        ("https://api.anthropic.com./v1/messages", None),
        ("https://openrouter.ai/api/v1/chat/completions", None),
        ("https://api.anthropic.com@proxy.invalid/v1/messages", None),
        ("https://api.anthropic.com/v1/messages?route=other", None),
        ("https://api.anthropic.com/v1/messages#other", None),
        ("not-a-url", None),
    ] {
        frame.endpoint = endpoint.into();
        assert_eq!(
            cfg.profile.prompt_cache_lifetime(&frame),
            expected,
            "{endpoint}"
        );
    }
    frame.endpoint = "https://api.anthropic.com/v1/messages".into();
    for wire in Wire::ALL {
        frame.wire = wire;
        let expected = (wire == Wire::AnthropicMessages).then_some(3600);
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), expected);
    }
}

#[test]
fn warming_config_and_metadata_never_change_generated_frames_or_history() {
    use lh_core::conversation::{Message, Role};
    let messages = vec![Message::text(Role::User, "unchanged history".into())];
    let before = messages.clone();
    for wire in Wire::ALL {
        let mut cfg = config(profile(json!({
            "wire": wire, "max_tokens": 10,
            "extra_body": {"provider_option": "unchanged"},
        })))
        .unwrap();
        let frame = frame(&cfg, &messages);
        let bytes = serde_json::to_vec(&frame).unwrap();
        cfg.file.cache_warming = warming::Mode::Idle;
        cfg.profile.prompt_cache = Some(PromptCache {
            short: Some(Int(900)),
            long: Some(Int(7200)),
        });
        let expected = if wire == Wire::AnthropicMessages {
            7200
        } else {
            900
        };
        assert_eq!(cfg.profile.prompt_cache_lifetime(&frame), Some(expected));
        assert_eq!(lh_config::settings::frame(&cfg, &messages), frame);
        assert_eq!(serde_json::to_vec(&frame).unwrap(), bytes);
        assert_eq!(messages, before);
        let fields = serde_json::to_value(&frame).unwrap();
        assert!(fields.get("prompt_cache").is_none());
        assert!(fields.get("cache_warming").is_none());
        assert_eq!(
            fields["extra_body"],
            json!({"provider_option": "unchanged"})
        );
    }
}
