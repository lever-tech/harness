use super::*;
use lh_config::{layer::DEFAULT, settings::frame};
use lh_testkit::{TempDir, tempdir};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A config from `source` as the loader reads it, holding no include.
fn from_source(path: &Path, profile: Option<&str>, source: Arc<str>) -> Result<Config> {
    let source = fixture(source.to_string());
    let tree = Tree::load(path, &mut |path| Ok(Source { path: path.to_owned(), label: crate::error::home(path), text: source.clone() }))?;
    Config::parse(path, profile, &tree)
}
fn config(value: Value) -> Result<Config> {
    from_source(
        Path::new("/tmp/config.yaml"),
        None,
        value.to_string().into(),
    )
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
    std::fs::write(path, fixture(text.to_string())).unwrap();
}
/// Legacy flat fixtures are translated in one shared testkit adapter.
fn fixture(text: String) -> String {
    serde_json::from_str::<Value>(&text).ok().filter(|value| value.get("profiles").is_some())
        .map_or(text, |value| lh_testkit::config(value).to_string())
}
/// Asserts `result` failed as `name`, its report holding `text`.
fn fails<T>(result: Result<T>, name: &str, text: &str) -> Error {
    let error = result.err().unwrap();
    let report = error.report(false);
    assert_eq!(error.name(), name, "{report}");
    assert!(report.contains(text), "{report}");
    error
}
fn prompts(p: &mut Prompts) -> [&mut String; 4] {
    [
        &mut p.instructions,
        &mut p.compact,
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
    assert!(cfg.prompts.shells.is_empty());
    std::fs::remove_file(tmp.path().join("b.md")).unwrap();
    fails(Config::load(&path, None), "FileNotFound", "field `rules`");
    // Unset, every prompt is built in; a profile sets its own.
    let mut cfg = config(profile(json!({}))).unwrap();
    let built = [INSTRUCTIONS, COMPACT, MCP, AGENT];
    assert_eq!(prompts(&mut cfg.prompts).map(|p| p.clone()), built);
    let cfg = config(profile(json!({"rules": []}))).unwrap();
    assert_eq!(cfg.prompts.instructions, "");
    fails(
        config(profile(json!({"compact": []}))),
        "InvalidPrompt",
        "compact",
    );
    let other = profile(json!({"tool_descriptions": {"other": "a.md"}}));
    assert_eq!(error(other), "InvalidConfig");
}


#[test]
fn model_override_does_not_rebind_configured_rates() {
    let mut cfg = config(profile(json!({
        "cost": {"input_usd_per_million": 1.0, "output_usd_per_million": 2.0}
    })))
    .unwrap();
    cfg.variables = Arc::new(Variables::new(Vec::new()));
    let configured = frame(&cfg, &[]);
    cfg.profile.id = "different-model".into();
    let requested = frame(&cfg, &[]);
    assert_eq!(requested.model, "different-model");
    assert!(cfg.profile.rates(&requested.model).is_none());
    assert!(cfg.profile.cost.is_some(), "keep the UI's price preference");
    let restored = cfg.clone();
    let profile = &restored.profile;
    assert_eq!(profile.id, "different-model");
    assert!(profile.rates(&requested.model).is_none());
    let rates = profile.rates(&configured.model).unwrap();
    assert_eq!(rates.input_usd_per_million, 1.0);
    assert_eq!(rates.output_usd_per_million, 2.0);
    assert!(profile.cost.is_some());
}





#[test]
fn the_default_is_a_config_that_runs_as_written() {
    let tmp = tempdir();
    let path = tmp.path().join("config.yaml");
    std::fs::write(&path, DEFAULT).unwrap();
    let cfg = Config::load(&path, None).unwrap();
    assert_eq!(cfg.name, "claude");
    assert_eq!(cfg.profiles, ["claude", "openrouter", "chatgpt"]);
    assert_eq!(cfg.prompts.instructions, INSTRUCTIONS);
    assert_eq!(
        cfg.profile.shells,
        [("shell".into(), lh_config::layer::SHELL.into())]
    );
    Config::load(&path, Some("openrouter")).unwrap();
    // ChatGPT ships without a model: the placeholder is refused.
    let error = Config::load(&path, Some("chatgpt")).err().unwrap();
    assert!(error.report(false).contains("model id"), "{error}");
}
