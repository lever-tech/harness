use super::*;
use lh_config::layer::DEFAULT;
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
        "profiles":{"home":{"model":"models/strong","agents":["crew/lead"],"shells":[]}},
        "crew":{"include":"linked","with":{"m":"models/strong","rules":"mine.md"}}
    });
    std::fs::write(&path, source.to_string()).unwrap();
    let cfg = Config::load(&path, Some("crew/lead"), None).unwrap();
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
    let error = Config::load(&path, Some("home"), None).err().unwrap();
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
    let error = Config::load(&path, None, None).err().unwrap();
    assert_eq!(error.name(), "IncludeCycle");
    assert!(error.report(false).contains("line: 1"));
}

#[test]
fn authentication_settings_do_not_require_a_usable_model_or_read_prompts() {
    let tmp = tempdir();
    let path = tmp.path().join("config.yaml");
    let source = json!({"profiles":{"chatgpt":{
        "model":{"id":"MODEL","provider":{"endpoint":"https://chatgpt.com/backend-api/codex/responses","ca_file":"ca.pem","proxy_env":true}},
        "rules":["not-created.md"],"shells":[]
    }}});
    std::fs::write(&path, source.to_string()).unwrap();
    let (ca, proxy) = Config::authentication(&path).unwrap();
    assert!(proxy);
    assert_eq!(
        ca.unwrap(),
        tmp.path().canonicalize().unwrap().join("ca.pem")
    );
    assert!(Config::load(&path, None, None).is_err());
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
    let loaded = Config::load(&root.join("home/config.yaml"), None, None);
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
    let loaded = Config::load(&root.join("home/config.yaml"), None, None);
    assert_eq!(loaded.err().expect("foreign include").name(), "PathEscapes");
    std::fs::write(root.join("crew/config.yaml"), "more: {include: back}\n").unwrap();
    std::os::unix::fs::symlink(root.join("home"), root.join("crew/back")).unwrap();
    let loaded = Config::load(&root.join("home/config.yaml"), None, None);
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
        "shells: [{shell: {command: [sh], description: out/file}, name: shell}]",
        "mounts: {data: out}",
        "private_mounts: {data: out}",
        "policy: {shell: [./out/file]}",
        "mcp: [{name: x, server: {command: [./out/file]}}]",
    ] {
        let source = format!(
            "profiles: {{lead: {{model: {{id: m, provider: {{endpoint: https://provider.invalid}}}}, {extra}}}}}\n"
        );
        std::fs::write(root.join("crew/config.yaml"), source).unwrap();
        let error = Config::load(&root.join("home/config.yaml"), None, None)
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
        Config::authentication(&root.join("home/config.yaml"))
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
    let cfg = Config::load(&root.join("home/config.yaml"), None, None).unwrap();
    assert_eq!(cfg.prompts.instructions, "Given by home.");
    let source = format!(
        "crew: {{include: ../crew, with: {{model: {model}, extra: mine.md}}, replace: {{profiles/lead: {{model: {model}, rules: [mine.md]}}}}}}\n"
    );
    std::fs::write(root.join("home/config.yaml"), source).unwrap();
    assert_eq!(
        Config::load(&root.join("home/config.yaml"), None, None)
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
    let mut merge = String::new();
    let mut shells = String::new();
    for line in footer.lines() {
        let Some(example) = line.strip_prefix("#   ") else {
            continue;
        };
        // The footer aligns prose after the YAML snippet. Only the snippet
        // is uncommented; each one is inserted at the scope it demonstrates.
        let example = example.trim_start().split("  ").next().unwrap();
        let key = example.split(':').next().unwrap();
        let value = example
            .split_once(": ")
            .map(|(_, value)| value)
            .unwrap_or("");
        // A record is written at the file's root, a field of the profile in
        // the profile, and a merge under what it merges into.
        let record = matches!(key, "crew" | "servers") || value.starts_with('{');
        if matches!(key, "base" | "profiles") {
            merge += &format!("{example}\n");
        } else if key == "box" {
            shells += &format!("  {example}\n");
        } else if record {
            entries += &format!("{example}\n");
        } else {
            profile += &format!("    {example}\n");
        }
        count += 1;
    }
    assert_eq!(count, 10);
    let source = DEFAULT.replace(
        "  claude: {model: models/claude, shells: [shells/shell]}\n",
        &format!("  claude:\n    model: models/claude\n{profile}"),
    );
    let source = source.replace("shells:\n", &format!("shells:\n{shells}")) + &entries;
    std::fs::write(root.join("lh/config.yaml"), source).unwrap();
    let cfg = Config::load(&root.join("lh/config.yaml"), None, None).unwrap();
    assert_eq!(cfg.prompts.instructions, "Example instructions.");
    let boxed = &cfg.profile.shells[0];
    assert_eq!(boxed.name, "box");
    assert_eq!(boxed.command.words(), ["ssh", "-T", "box"]);
    assert_eq!(boxed.input, lh_core::argv::InputMode::Stdin);
    assert_eq!(cfg.profile.servers(), ["slack"]);
    assert_eq!(cfg.profile.agents, ["openrouter"]);

    let source = DEFAULT.split("profiles:\n").next().unwrap().to_owned() + &merge;
    std::fs::write(root.join("lh/config.yaml"), source).unwrap();
    let cfg = Config::load(&root.join("lh/config.yaml"), None, None).unwrap();
    assert_eq!(cfg.prompts.instructions, "Example instructions.");
    assert_eq!(
        cfg.profile.policy.rules("shell").decide("rm x").verdict(),
        &lh_core::policy::Verdict::Action(lh_core::policy::Action::Ask)
    );
}
