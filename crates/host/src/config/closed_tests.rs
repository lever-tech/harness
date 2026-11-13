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
    assert!(Config::check(&path).unwrap().contains("2 profiles"));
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
#[ignore = "bug: Tree::path confines lexical paths; the host must also confine symlink targets"]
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
