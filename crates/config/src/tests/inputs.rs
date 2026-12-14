//! Models through a crew's inputs: a model the root names and a crew is given
//! by `with:` reads as the root's model, canonical, to every child under it.
//! `default` names a model in the root file, wherever the child is written.

use super::{closed::files, *};

/// A model record with provider id `id`.
fn model(id: &str) -> String {
    format!("{{id: {id}, provider: {{endpoint: https://provider.invalid/x}}}}")
}

/// The root file: a named `big` model, the crew bound to it through `m`, and
/// `home` starting the crew's `lead`.
fn root(extra: &str) -> String {
    format!(
        "models: {{big: {big}, own: {own}}}\n\
         profiles: {{home: {{model: models/own, agents: [crew/lead]}}}}\n\
         crew: {{include: crew.yaml, with: {{m: models/big}}}}\n{extra}",
        big = model("big-id"),
        own = model("own-id"),
    )
}

/// The prompts `parse` gives: a real `compact`, so the load reads them.
fn prompts() -> Prompts {
    Prompts {
        compact: "Summarize.".into(),
        ..Default::default()
    }
}

/// The profiles of `tree`, with the built-in prompts.
fn parse(tree: &Tree, requested: Option<&str>) -> Result<Config> {
    Config::parse(
        Path::new("/home/config.yaml"),
        tree,
        requested,
        None,
        |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        },
    )
}

/// The model `parent` gives its child `name`, by visible name (`crew/NAME`
/// inside a crew), as the daemon reads it: the parent's `agent_models`,
/// canonical. `None` when the child keeps its own.
fn given_to(tree: &Tree, parent: &str, name: &str) -> Result<Option<String>> {
    Ok(parse(tree, Some(parent))?
        .profile
        .agent_models
        .get(name)
        .cloned())
}

#[test]
fn an_input_bound_parent_model_is_inherited_by_its_child() {
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [helper]}}\nhelper: {}\n";
    let tree = files(&[("/home/config.yaml", &root("")), ("/home/crew.yaml", crew)]).unwrap();
    assert_eq!(
        parse(&tree, Some("crew/lead")).unwrap().profile.id,
        "big-id"
    );
    assert_eq!(
        given_to(&tree, "crew/lead", "crew/helper")
            .unwrap()
            .as_deref(),
        Some("models/big")
    );
}

#[test]
fn an_input_bound_entry_model_is_accepted_and_canonical() {
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [{profile: helper, model: m}]}}\nhelper: {}\n";
    let tree = files(&[("/home/config.yaml", &root("")), ("/home/crew.yaml", crew)]).unwrap();
    assert_eq!(
        given_to(&tree, "crew/lead", "crew/helper")
            .unwrap()
            .as_deref(),
        Some("models/big")
    );
}

#[test]
fn an_input_bound_middle_child_passes_its_model_to_a_grandchild() {
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [mid]}}\n\
                mid: {model: m, agents: [leaf]}\nleaf: {}\n";
    let tree = files(&[("/home/config.yaml", &root("")), ("/home/crew.yaml", crew)]).unwrap();
    // `mid` names its own model, so `lead` gives it none; `mid` passes its
    // model, the input-bound `big`, to the leaf that has none of its own.
    assert_eq!(given_to(&tree, "crew/lead", "crew/mid").unwrap(), None);
    assert_eq!(
        given_to(&tree, "crew/mid", "crew/leaf").unwrap().as_deref(),
        Some("models/big")
    );
}

#[test]
fn a_root_default_model_resolves_in_the_root_not_the_childs_file() {
    // `helper` names no model and its parent names none either: both fall to
    // the root's `default`, whose name lives in the root file.
    let root = format!(
        "models: {{other: {other}}}\ndefault: {{profile: home, model: other}}\n\
         profiles: {{home: {{agents: [crew/lead]}}}}\n\
         crew: {{include: crew.yaml}}\n",
        other = model("other-id"),
    );
    let crew = "profiles: {lead: {agents: [helper]}}\nhelper: {}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    assert_eq!(
        parse(&tree, Some("crew/helper")).unwrap().profile.id,
        "other-id"
    );
}

#[test]
fn an_input_bound_to_an_inline_model_gives_the_child_no_name_to_take() {
    // `m` is bound to a record written in place: nothing to pass down. The
    // child takes `default`'s model, as it would with no parent at all, and
    // never the input's own path (`crew/m`), which names no model.
    let root = format!(
        "models: {{own: {own}, other: {other}}}\n\
         default: {{profile: home, model: models/other}}\n\
         profiles: {{home: {{model: models/own, agents: [crew/lead]}}}}\n\
         crew: {{include: crew.yaml, with: {{m: {inline}}}}}\n",
        own = model("own-id"),
        other = model("other-id"),
        inline = model("inline-id"),
    );
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [helper]}}\nhelper: {}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    assert_eq!(
        parse(&tree, Some("crew/lead")).unwrap().profile.id,
        "inline-id"
    );
    assert_eq!(given_to(&tree, "crew/lead", "crew/helper").unwrap(), None);
    assert_eq!(
        parse(&tree, Some("crew/helper")).unwrap().profile.id,
        "other-id"
    );
}

#[test]
fn a_name_and_its_canonical_id_resolve_to_one_model_id() {
    // The daemon compares a client's name with a kept model by this id, so the
    // short name and the canonical `models/` form must agree, and a name the
    // file lacks must be refused as the load refuses it.
    let plain = format!(
        "models: {{big: {big}}}\nprofiles: {{home: {{model: models/big}}}}\n",
        big = model("big-id"),
    );
    let tree = files(&[("/home/config.yaml", &plain)]).unwrap();
    let by_name = parse(&tree, Some("home")).unwrap();
    assert_eq!(
        by_name.model_id.as_deref(),
        Some("models/big"),
        "the profile's own model has its canonical id"
    );
    let inline = format!(
        "models: {{big: {big}}}\nprofiles: {{home: {{model: {inline}}}}}\n",
        big = model("big-id"),
        inline = model("inline-id"),
    );
    let tree = files(&[("/home/config.yaml", &inline)]).unwrap();
    assert_eq!(
        parse(&tree, Some("home")).unwrap().model_id,
        None,
        "a model written in place has no id"
    );
    let short = Config::parse(
        Path::new("/home/config.yaml"),
        &tree,
        Some("home"),
        Some("big"),
        |_| Ok(prompts()),
    )
    .unwrap();
    let canonical = Config::parse(
        Path::new("/home/config.yaml"),
        &tree,
        Some("home"),
        Some("models/big"),
        |_| Ok(prompts()),
    )
    .unwrap();
    assert_eq!(short.model_id.as_deref(), Some("models/big"));
    assert_eq!(short.model_id, canonical.model_id);
    let missing = Config::parse(
        Path::new("/home/config.yaml"),
        &tree,
        Some("home"),
        Some("nope"),
        |_| Ok(prompts()),
    );
    assert!(missing.is_err(), "an unknown name is refused");
}
