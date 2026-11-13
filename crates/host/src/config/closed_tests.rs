use super::*;
use lh_testkit::tempdir;
use serde_json::json;

#[test]
fn closed_includes_follow_symlinks_use_canonical_identity_and_read_reachable_prompts() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    let crew = root.join("crew");
    std::fs::create_dir(&crew).unwrap();
    std::fs::write(root.join("mine.md"), "From home.").unwrap();
    std::fs::write(crew.join("lead.md"), "From crew.").unwrap();
    std::fs::write(
        crew.join("config.yaml"),
        "inputs: [m, rules]\nprofiles:\n  lead: {model: m, rules: [lead.md, rules]}\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(&crew, root.join("linked")).unwrap();
    let path = root.join("config.yaml");
    let model = json!({"id":"m","provider":{"endpoint":"https://provider.invalid/x","api_key_command":"exit 99"}});
    let source = json!({
        "models":{"strong":model},
        "profiles":{"home":{"model":"models/strong","agents":["crew/lead"],"shell":"exit 99"}},
        "crew":{"include":"linked","with":{"m":"models/strong","rules":"mine.md"}}
    });
    std::fs::write(&path, source.to_string()).unwrap();
    let cfg = Config::load(&path, Some("crew/lead")).unwrap();
    assert_eq!(cfg.prompts.instructions, "From crew.From home.");
    assert!(
        Config::check(&path)
            .unwrap()
            .report(false)
            .contains("2 profiles")
    );
    assert!(
        Config::show(&path, Some("crew/lead"))
            .unwrap()
            .contains("config.yaml:1")
    );
    std::fs::remove_file(root.join("mine.md")).unwrap();
    let error = Config::load(&path, Some("home")).err().unwrap();
    assert_eq!(error.name(), "FileNotFound");
    assert!(error.report(false).contains("mine.md"));
    // No launcher, key command, or server was run by any of these reads.
}

#[test]
fn canonical_symlink_include_cycles_are_detected_before_schema_reading() {
    let tmp = tempdir();
    let path = tmp.path().join("config.yaml");
    std::os::unix::fs::symlink("config.yaml", tmp.path().join("again.yaml")).unwrap();
    std::fs::write(&path, "a: {include: again.yaml}\n").unwrap();
    let error = Config::load(&path, None).err().unwrap();
    assert_eq!(error.name(), "IncludeCycle");
    assert!(error.report(false).contains("line: 1"));
}

#[test]
fn authentication_settings_do_not_require_a_usable_model_or_read_prompts() {
    let tmp = tempdir();
    let path = tmp.path().join("config.yaml");
    let source = json!({"profiles":{"chatgpt":{
        "model":{"id":"MODEL","provider":{"endpoint":"https://chatgpt.com/backend-api/codex/responses","ca_file":"ca.pem","proxy_env":true}},
        "rules":["not-created.md"],"shell":"exit 99"
    }}});
    std::fs::write(&path, source.to_string()).unwrap();
    let file = Config::file(&path).unwrap();
    assert!(file.proxy_env);
    assert_eq!(
        file.ca_file.unwrap(),
        tmp.path().canonicalize().unwrap().join("ca.pem")
    );
    assert!(Config::load(&path, None).is_err());
}

#[test]
fn a_foreign_rule_symlink_cannot_read_outside_its_directory() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::create_dir(root.join("crew")).unwrap();
    std::fs::write(root.join("secret.md"), "outside crew").unwrap();
    std::os::unix::fs::symlink(root.join("secret.md"), root.join("crew/rules.md")).unwrap();
    std::fs::write(root.join("crew/config.yaml"), "profiles: {lead: {model: {id: m, provider: {endpoint: https://provider.invalid/x}}, rules: [rules.md]}}\n").unwrap();
    std::fs::write(root.join("home/config.yaml"), "crew: {include: ../crew}\n").unwrap();
    let loaded = Config::load(&root.join("home/config.yaml"), None);
    assert_eq!(
        loaded
            .err()
            .expect("a foreign symlink must be confined")
            .name(),
        "PathEscapes"
    );
}

#[test]
fn a_symlink_include_is_foreign_by_its_canonical_path() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::create_dir(root.join("crew")).unwrap();
    std::fs::write(root.join("secret.md"), "outside crew").unwrap();
    std::os::unix::fs::symlink(root.join("crew"), root.join("home/linked")).unwrap();
    std::fs::write(root.join("crew/config.yaml"), "profiles: {lead: {model: {id: m, provider: {endpoint: https://provider.invalid/x}}, rules: [../secret.md]}}\n").unwrap();
    std::fs::write(root.join("home/config.yaml"), "crew: {include: linked}\n").unwrap();
    let loaded = Config::load(&root.join("home/config.yaml"), None);
    assert_eq!(loaded.err().expect("foreign include").name(), "PathEscapes");
    std::fs::write(root.join("crew/config.yaml"), "more: {include: back}\n").unwrap();
    std::os::unix::fs::symlink(root.join("home"), root.join("crew/back")).unwrap();
    let loaded = Config::load(&root.join("home/config.yaml"), None);
    assert_eq!(
        loaded
            .err()
            .expect("foreign include cannot follow a link out")
            .name(),
        "PathEscapes"
    );
}

#[test]
fn every_foreign_path_kind_is_confined_before_prompt_reading() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::create_dir(root.join("crew")).unwrap();
    std::fs::create_dir(root.join("outside")).unwrap();
    std::fs::write(root.join("outside/file"), "Not a command.").unwrap();
    std::os::unix::fs::symlink(root.join("outside"), root.join("crew/out")).unwrap();
    std::fs::write(root.join("home/config.yaml"), "crew: {include: ../crew}\n").unwrap();
    for extra in [
        "rules: [out/file]",
        "compact: [out/file]",
        "tool_descriptions: {shell: out/file}",
        "mounts: {data: {dir: out, model: none}}",
        "policy: {shell: [./out/file]}",
        "mcp: [{name: x, server: {command: [./out/file]}}]",
    ] {
        let source = format!(
            "profiles: {{lead: {{model: {{id: m, provider: {{endpoint: https://provider.invalid}}}}, {extra}}}}}\n"
        );
        std::fs::write(root.join("crew/config.yaml"), source).unwrap();
        let error = Config::load(&root.join("home/config.yaml"), None)
            .err()
            .unwrap();
        assert_eq!(error.name(), "PathEscapes", "{extra}: {error}");
        let report = error.report(false);
        assert!(
            report.contains("crew/out") && report.contains("directory:"),
            "{report}"
        );
    }
    std::fs::write(root.join("crew/config.yaml"), "profiles: {lead: {model: {id: m, provider: {endpoint: https://provider.invalid, ca_file: out/file}}}}\n").unwrap();
    assert_eq!(
        Config::file(&root.join("home/config.yaml"))
            .err()
            .unwrap()
            .name(),
        "PathEscapes"
    );
}

#[test]
fn a_given_path_keeps_its_givers_reach_including_through_replace() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("home")).unwrap();
    std::fs::create_dir(root.join("crew")).unwrap();
    std::fs::write(root.join("outside.md"), "Given by home.").unwrap();
    std::os::unix::fs::symlink(root.join("outside.md"), root.join("home/mine.md")).unwrap();
    std::fs::write(
        root.join("crew/config.yaml"),
        "inputs: [model, extra]\nprofiles: {lead: {model: model, rules: [extra]}}\n",
    )
    .unwrap();
    let model = "{id: m, provider: {endpoint: https://provider.invalid}}";
    let source = format!("crew: {{include: ../crew, with: {{model: {model}, extra: mine.md}}}}\n");
    std::fs::write(root.join("home/config.yaml"), source).unwrap();
    let cfg = Config::load(&root.join("home/config.yaml"), None).unwrap();
    assert_eq!(cfg.prompts.instructions, "Given by home.");
    let source = format!(
        "crew: {{include: ../crew, with: {{model: {model}, extra: mine.md}}, replace: {{profiles/lead: {{model: {model}, rules: [mine.md]}}}}}}\n"
    );
    std::fs::write(root.join("home/config.yaml"), source).unwrap();
    assert_eq!(
        Config::load(&root.join("home/config.yaml"), None)
            .unwrap()
            .prompts
            .instructions,
        "Given by home."
    );
}

#[test]
fn all_starter_footer_examples_load_together_without_running_anything() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("lh")).unwrap();
    std::fs::create_dir(root.join("crew")).unwrap();
    std::fs::write(
        root.join("crew/config.yaml"),
        "inputs: [strong]\nprofiles: {helper: {model: strong}}\n",
    )
    .unwrap();
    std::fs::write(root.join("lh/instructions.md"), "Example instructions.").unwrap();
    let footer = DEFAULT
        .split("# More that a profile may set;")
        .nth(1)
        .unwrap();
    let mut profile = String::new();
    let mut entries = String::new();
    let mut count = 0;
    for line in footer.lines() {
        let Some(example) = line.strip_prefix("#   ") else {
            continue;
        };
        // The footer aligns prose after the YAML snippet. Only the snippet
        // is uncommented; each one is inserted at the scope it demonstrates.
        let example = example.trim_start().split("  ").next().unwrap();
        if example.starts_with("crew:") || example.starts_with("servers:") {
            entries += &format!("{example}\n");
        } else {
            profile += &format!("    {example}\n");
        }
        count += 1;
    }
    assert_eq!(count, 6);
    let source = DEFAULT.replace(
        "  claude: {model: models/claude}\n",
        &format!("  claude:\n    model: models/claude\n{profile}"),
    ) + &entries;
    std::fs::write(root.join("lh/config.yaml"), source).unwrap();
    let cfg = Config::load(&root.join("lh/config.yaml"), None).unwrap();
    assert_eq!(cfg.prompts.instructions, "Example instructions.");
    assert_eq!(cfg.profile.servers(), ["slack"]);
    assert_eq!(cfg.profile.agents, ["openrouter"]);
}

#[test]
fn starter_explanations_are_the_requested_header_and_footer() {
    let header = r#"# lh configuration. `lh config help` lists every field, `lh config check`
# checks this file without running anything, and `lh config show` prints what
# a profile gets and the line each value comes from.
#
# A profile is what you start: `lh --profile NAME`, or `default` below. It
# names a model, and a model names its provider. A name is a path in this
# file: models/claude is the key `claude` under `models`. The keys
# `providers`, `models` and `servers` are yours to name and arrange; only
# `default`, `profiles` and `inputs` belong to lh.
"#;
    let footer = r#"# More that a profile may set; `lh config help` has the rest:
#   rules: [instructions.md]      the system prompt, in place of the built-in
#   mcp: [servers/slack]          MCP servers it may use, defined under any key:
#                                 servers: {slack: {command: [mcp-slack]}}
#   agents: [openrouter]          profiles it may start as children
#   policy: {shell: {'rm .*': ask}}   what needs your approval
# Share a setup between files or people with an include:
#   crew: {include: ../crew, with: {strong: models/claude}}
# Nothing is merged or inherited. An alias (&name, *name) repeats a whole value.
"#;
    assert!(DEFAULT.starts_with(header));
    assert!(DEFAULT.ends_with(footer));
}
