//! Shadowing: a profile starts an agent under a name of its own.
//!
//! `agents:` names the profiles a model may start, each by name or under
//! a name this profile keeps for it, the way `shells:` and `mcp:` take a
//! `{profile, name}` selection. Everything the parent's model sees and
//! calls, and every message the parent reads, uses that visible name;
//! resolving it to the profile that runs is the daemon's. These tests pin
//! what the file says — visible names in the order written, and
//! `agent_targets` for the shadowed ones — and that the graph, the cycle
//! check and the policy walk read the *target*.

use super::{closed::files, *};

/// The map a model is, written inline once.
const INLINE: &str = "{id: m, provider: {endpoint: https://provider.invalid/x}}";

/// A tree of the one file, as written.
fn written(body: &str) -> Tree {
    files(&[("/home/config.yaml", body)]).unwrap()
}

/// A tree of the one file, with `models` holding `m` and listing `profiles`.
fn listed(profiles: &str) -> Tree {
    written(&format!("models: {{m: {INLINE}}}\nprofiles:\n{profiles}"))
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

/// The tree's `home` profile.
fn home(profiles: &str) -> Config {
    parse(&listed(profiles), Some("home")).unwrap()
}

/// What `lh config show` writes for the tree's `home` profile.
fn shown(profiles: &str) -> String {
    let tree = listed(profiles);
    let cfg = parse(&tree, Some("home")).unwrap();

    crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap()
}

/// The check's report for `profiles`, and its errors by name.
fn checked(profiles: &str) -> (String, Vec<String>) {
    checked_tree(&listed(profiles))
}

fn checked_tree(tree: &Tree) -> (String, Vec<String>) {
    let check = crate::check::check(Path::new("/home/config.yaml"), tree, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();
    let names = (check.errors.iter())
        .map(|error| error.name().to_owned())
        .collect();

    (check.report(false), names)
}

#[test]
fn a_profile_starts_an_agent_under_a_name_of_its_own() {
    let cfg = home(
        "  home:
    model: models/m
    agents: [{profile: builder-qwen, name: builder}, scout]
  builder-qwen: {model: models/m, description: Qwen builds.}
  scout: {model: models/m, description: Qwen reads.}
",
    );

    assert_eq!(cfg.profile.agents, ["builder", "scout"]);
    assert_eq!(cfg.profile.agent_targets["builder"], "builder-qwen");
    assert!(!cfg.profile.agent_targets.contains_key("scout"));
    assert_eq!(cfg.profile.agent_descriptions["builder"], "Qwen builds.");
    assert_eq!(cfg.profile.agent_descriptions["scout"], "Qwen reads.");
}

#[test]
fn a_shadowed_agent_shows_as_the_selection_that_named_it() {
    let shown = shown(
        "  home:
    model: models/m
    agents: [{profile: builder-qwen, name: builder}, scout]
  builder-qwen: {model: models/m}
  scout: {model: models/m}
",
    );

    assert!(
        shown.contains(r#"agents: [{"name":"builder","profile":"builder-qwen"},"scout"]"#),
        "{shown}"
    );
}

#[test]
fn an_agent_written_as_a_record_keeps_the_profiles_own_name() {
    let cfg = home(
        "  home:
    model: models/m
    agents: [{profile: builder}, scout]
  builder: {model: models/m}
  scout: {model: models/m}
",
    );

    assert_eq!(cfg.profile.agents, ["builder", "scout"]);
    assert!(cfg.profile.agent_targets.is_empty());

    // A record that names no name is written back as the plain name.
    let written = shown(
        "  home:
    model: models/m
    agents: [{profile: builder}, scout]
  builder: {model: models/m}
  scout: {model: models/m}
",
    );
    assert!(
        written.contains(r#"agents: ["builder","scout"]"#),
        "{written}"
    );
}

#[test]
fn a_shadowed_name_leaves_the_target_unnamed_to_the_parent() {
    let cfg = home(
        "  home:
    model: models/m
    agents: [{profile: reviewer, name: builder}]
  reviewer: {model: models/m}
",
    );

    assert_eq!(cfg.profile.agents, ["builder"]);
    assert_eq!(cfg.profile.agent_targets["builder"], "reviewer");
}

#[test]
fn the_target_of_an_alias_is_the_name_the_givers_file_lists() {
    let root = format!(
        "profiles: {{home: {{model: {INLINE}, agents: [{{profile: crew/lead, name: boss}}]}}}}\ncrew: {{include: crew.yaml, with: {{m: {INLINE}}}}}\n"
    );
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [helper]}}\nhelper: {model: m}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agents, ["boss"]);
    assert_eq!(cfg.profile.agent_targets["boss"], "crew/lead");
    // The crew reads its own file's names, shadowing and all.
    assert!(
        parse(&tree, Some("crew/lead"))
            .unwrap()
            .profile
            .agent_targets
            .is_empty()
    );
}

#[test]
fn two_agents_of_one_visible_name_are_refused() {
    let error = parse(
        &listed(
            "  home:
    model: models/m
    agents: [scout, {profile: other, name: scout}]
  scout: {model: models/m}
  other: {model: models/m}
",
        ),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
    assert!(
        error.report(false).contains("duplicate visible agent name"),
        "{error}"
    );
}

#[test]
fn an_agent_record_takes_only_profile_and_name() {
    let error = parse(
        &listed(
            "  home:
    model: models/m
    agents: [{profile: helper, alias: builder}]
  helper: {model: models/m}
",
        ),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
    assert!(error.report(false).contains("alias"), "{error}");
}

#[test]
fn an_agent_record_takes_a_model_without_a_name() {
    let tree = two_models(
        "  home: {model: models/m, agents: [{profile: helper, model: other}]}
  helper: {description: Takes the model its entry names.}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agents, ["helper"]);
    assert_eq!(cfg.profile.agent_models["helper"], "models/other");
}

#[test]
fn an_agent_record_takes_an_effort_in_order() {
    let tree = two_models(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, effort: [xhigh, high]}, scout]}
  helper: {model: models/m}
  scout: {model: models/m}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agents, ["builder", "scout"]);
    assert_eq!(
        cfg.profile.agent_efforts["builder"],
        [Effort::XHigh, Effort::High]
    );
    assert!(!cfg.profile.agent_efforts.contains_key("scout"));
}

#[test]
fn an_agents_entry_effort_names_one_effort_once() {
    let error = parse(
        &two_models(
            "  home: {model: models/m, agents: [{profile: helper, name: builder, effort: [low, low]}]}
  helper: {model: models/m}
",
        ),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
    assert!(
        error.report(false).contains("an effort is named once"),
        "{error}"
    );
}

#[test]
fn an_agent_record_that_names_no_profile_is_refused() {
    let error = parse(
        &listed(
            "  home:
    model: models/m
    agents: [{name: builder}]
  helper: {model: models/m}
",
        ),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
}

#[test]
fn a_shadowed_name_is_a_name_and_nothing_looser() {
    for name in ["Bad Name", "", "a/b", &"x".repeat(65)] {
        let error = parse(
            &listed(&format!(
                "  home: {{model: models/m, agents: [{{profile: helper, name: \"{name}\"}}]}}\n  helper: {{model: models/m}}\n"
            )),
            Some("home"),
        )
        .err()
        .unwrap_or_else(|| panic!("{name} names an agent"));

        assert_eq!(error.name(), "InvalidAgentName", "{name}: {error}");
        assert!(
            error
                .report(false)
                .contains("an agent's visible name is 1 to 64"),
            "{error}"
        );
    }
}

#[test]
fn a_cycle_through_an_alias_is_refused() {
    let error = parse(
        &listed(
            "  home: {model: models/m, agents: [{profile: helper, name: builder}]}
  helper: {model: models/m, agents: [{profile: home, name: chief}]}
",
        ),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "AgentCycle", "{error}");
    assert!(error.report(false).contains("helper"), "{error}");
}

#[test]
fn the_same_file_written_two_ways_reads_the_same() {
    let profiles = |agents: &str| {
        format!(
            "  home: {{model: models/m, agents: [{agents}]}}\n  helper: {{model: models/m, description: Qwen builds.}}\n"
        )
    };
    let shadowed = home(&profiles(r#"{profile: helper}"#));
    let plain = home(&profiles("helper"));

    assert_eq!(shadowed.profile.agents, plain.profile.agents);
    assert_eq!(shadowed.profile.agent_targets, plain.profile.agent_targets);
    assert_eq!(
        shadowed.profile.agent_descriptions,
        plain.profile.agent_descriptions
    );
}

#[test]
fn check_reads_a_policy_tool_of_an_aliased_agent() {
    // `db` is a shell of the target profile, so the policy key is alive.
    let body = |shadowed: bool| {
        format!(
            "models: {{m: {INLINE}}}
shells:
  db: {{command: [psql, -c]}}
profiles:
  home:
    model: models/m
{}    policy: {{db: allow}}
  helper: {{model: models/m, shells: [shells/db]}}
",
            if shadowed {
                "    agents: [{profile: helper, name: builder}]
"
            } else {
                ""
            }
        )
    };
    let (report, names) = checked_tree(&written(&body(true)));
    assert_eq!(names, Vec::<String>::new(), "{report}");

    // The same policy with no way to reach `db` says so.
    let (report, names) = checked_tree(&written(&body(false)));
    assert_eq!(names, ["UnknownTool"], "{report}");
    assert!(report.contains("policy tool `db`"), "{report}");
}

#[test]
fn check_says_what_is_wrong_with_an_aliased_agent_once() {
    let (report, names) = checked(
        "  home: {model: models/m, agents: [{profile: helper, name: builder}]}
  helper: {model: models/m, agents: [nowhere]}
",
    );

    assert!(!names.is_empty(), "{report}");
    assert_eq!(
        report.matches("nowhere").count(),
        1,
        "the same unknown profile, reported once\n{report}"
    );
}

/// Two models, `m` and `other`, and the `profiles` given.
fn two_models(profiles: &str) -> Tree {
    written(&format!(
        "models: {{m: {INLINE}, other: {{id: o, provider: {{endpoint: https://provider.invalid/x}}}}}}\nprofiles:\n{profiles}"
    ))
}

#[test]
fn a_child_with_no_model_takes_its_parents() {
    let tree = listed(
        "  home: {model: models/m, agents: [helper]}
  helper: {description: Takes the parent's model.}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agents, ["helper"]);
    assert_eq!(cfg.profile.agent_models["helper"], "models/m");
}

#[test]
fn a_child_inherits_through_a_child_with_no_model() {
    let tree = listed(
        "  home: {model: models/m, agents: [mid]}
  mid: {agents: [leaf]}
  leaf: {description: Two edges down.}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agent_models["mid"], "models/m");

    // `mid` has no model of its own, so `leaf` is given the one `mid` runs
    // on: the model `mid` is started on, here chosen for this run.
    let mid = Config::parse(
        Path::new("/home/config.yaml"),
        &tree,
        Some("mid"),
        Some("models/m"),
        |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        },
    )
    .unwrap();

    assert_eq!(mid.profile.agent_models["leaf"], "models/m");
}

#[test]
fn an_agents_entry_model_overrides_the_childs_own() {
    let tree = two_models(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, model: other}]}
  helper: {model: models/m}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agent_models["builder"], "models/other");
}

#[test]
fn an_agents_entry_model_is_resolved_in_the_root_that_writes_it() {
    let root = format!(
        "models: {{m: {INLINE}, big: {{id: root-big, provider: {{endpoint: https://provider.invalid/x}}}}}}\nprofiles: {{home: {{model: models/m, agents: [{{profile: crew/lead, name: boss, model: big}}]}}}}\ncrew: {{include: crew.yaml, with: {{m: {INLINE}}}}}\n"
    );
    let crew = "inputs: [m]\nmodels: {big: {id: crew-big, provider: {endpoint: https://provider.invalid/x}}}\nprofiles: {lead: {model: m}}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    let cfg = parse(&tree, Some("home")).unwrap();

    // The root writes `big`, so it is the root's `big`, not the crew's.
    assert_eq!(cfg.profile.agent_models["boss"], "models/big");
}

#[test]
fn an_agents_entry_model_is_resolved_in_the_crew_that_writes_it() {
    let root = format!(
        "models: {{m: {INLINE}, big: {{id: root-big, provider: {{endpoint: https://provider.invalid/x}}}}}}\nprofiles: {{home: {{model: models/m, agents: [crew/lead]}}}}\ncrew: {{include: crew.yaml, with: {{m: {INLINE}}}}}\n"
    );
    let crew = "inputs: [m]\nmodels: {big: {id: crew-big, provider: {endpoint: https://provider.invalid/x}}}\nprofiles: {lead: {model: m, agents: [{profile: helper, name: boss, model: big}]}, helper: {model: m}}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    let cfg = parse(&tree, Some("crew/lead")).unwrap();

    // The crew writes `big`, so it names the crew's own model, not the root's.
    assert_eq!(cfg.profile.agent_models["boss"], "crew/models/big");
}

#[test]
fn a_childs_own_model_beats_the_inherited_one() {
    let tree = two_models(
        "  home: {model: models/m, agents: [helper]}
  helper: {model: models/other}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert!(!cfg.profile.agent_models.contains_key("helper"));
}

#[test]
fn a_root_with_no_model_and_no_default_still_fails() {
    let error = parse(
        &listed("  home: {description: Names no model.}\n"),
        Some("home"),
    )
    .err()
    .unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
    assert!(error.report(false).contains("names no model"), "{error}");
}

#[test]
fn a_model_less_child_under_a_parent_with_one_parses() {
    // On base this is refused: the child is read as a root with no model.
    let tree = listed("  home: {model: models/m, agents: [helper]}\n  helper: {}\n");

    assert!(parse(&tree, Some("home")).is_ok());
}

#[test]
fn check_does_not_report_a_hidden_worker_reached_only_as_an_agent() {
    let (report, names) = checked(
        "  home: {model: models/m, agents: [worker]}
  worker: {hidden: true}
",
    );

    assert_eq!(names, Vec::<String>::new(), "{report}");
}

#[test]
fn check_still_reports_a_model_less_offered_profile() {
    let (report, names) = checked(
        "  home: {model: models/m}
  orphan: {description: Offered and names no model.}
",
    );

    assert_eq!(names, ["InvalidConfig"], "{report}");
    assert!(report.contains("names no model"), "{report}");
}

#[test]
fn a_child_with_no_model_takes_the_default_model() {
    let tree = written(&format!(
        "models: {{m: {INLINE}}}\ndefault: {{profile: home, model: models/m}}\nprofiles:\n  home: {{agents: [helper]}}\n  helper: {{description: Takes the default's model.}}\n"
    ));
    let cfg = parse(&tree, Some("home")).unwrap();

    assert_eq!(cfg.profile.agent_models["helper"], "models/m");
}

#[test]
fn an_agents_entry_naming_an_unknown_model_is_refused_at_the_entry() {
    let tree = listed(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, model: nope}]}
  helper: {model: models/m}
",
    );
    let error = parse(&tree, Some("home")).err().unwrap();

    assert_eq!(error.name(), "UnknownModel", "{error}");
    assert!(
        error.report(false).contains("`nope` names no model"),
        "{error}"
    );
    assert!(error.report(false).contains("line: 3"), "{error}");
}

#[test]
fn check_reports_an_unknown_entry_model_once() {
    let (report, names) = checked(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, model: nope}]}
  helper: {model: models/m}
",
    );

    assert_eq!(names, ["UnknownModel"], "{report}");
}

#[test]
fn show_writes_an_entry_model_and_no_inherited_one() {
    let tree = two_models(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, model: other}, scout]}
  helper: {model: models/m}
  scout: {}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();
    let text = crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap();

    assert!(
        text.contains(r#"{"model":"models/other","name":"builder","profile":"helper"}"#),
        "{text}"
    );
    assert!(text.contains(r#""scout""#), "{text}");
    assert!(!text.contains("models/m"), "{text}");
}

#[test]
fn show_writes_an_entry_effort_beside_its_model() {
    let tree = two_models(
        "  home: {model: models/m, agents: [{profile: helper, name: builder, model: other, effort: low}]}
  helper: {model: models/m}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();
    let text = crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap();

    assert!(
        text.contains(
            r#"{"effort":["low"],"model":"models/other","name":"builder","profile":"helper"}"#
        ),
        "{text}"
    );
}

#[test]
fn an_inline_parent_model_adds_no_entry_for_a_child_with_its_own() {
    let tree = listed(
        "  home: {model: {id: m2, provider: {endpoint: https://provider.invalid/x}}, agents: [helper]}
  helper: {model: models/m}
",
    );
    let cfg = parse(&tree, Some("home")).unwrap();

    assert!(cfg.profile.agent_models.is_empty());
}

#[test]
fn a_model_less_child_of_an_inline_parent_takes_default_as_it_would_alone() {
    // The one exception: an inline model has no name to pass down, so the
    // child resolves on its own, as it would with no parent at all.
    let tree = written(&format!(
        "models: {{m: {INLINE}}}\ndefault: {{profile: home, model: models/m}}\nprofiles:\n  home: {{model: {{id: inline-id, provider: {{endpoint: https://provider.invalid/x}}}}, agents: [helper]}}\n  helper: {{description: Takes the default's model.}}\n"
    ));
    let parent = parse(&tree, Some("home")).unwrap();
    let child = parse(&tree, Some("helper")).unwrap();

    assert_eq!(parent.profile.id, "inline-id");
    assert_eq!(child.profile.id, "m");
    assert!(!parent.profile.agent_models.contains_key("helper"));
}

#[test]
fn a_model_less_child_of_an_inline_parent_with_no_default_names_no_model() {
    let tree = listed(
        "  home: {model: {id: m2, provider: {endpoint: https://provider.invalid/x}}, agents: [helper]}
  helper: {description: Names no model.}
",
    );
    let error = parse(&tree, Some("home")).err().unwrap();

    assert_eq!(error.name(), "InvalidConfig", "{error}");
    assert!(error.report(false).contains("names no model"), "{error}");
}

#[test]
fn check_does_not_report_a_model_less_worker_written_before_its_parent() {
    let (report, names) = checked(
        "  worker: {hidden: true}
  home: {model: models/m, agents: [worker]}
",
    );

    assert_eq!(names, Vec::<String>::new(), "{report}");
}
