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
