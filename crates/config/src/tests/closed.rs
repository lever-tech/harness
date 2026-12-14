//! The schema consumes names and paths from closed file instances.
use super::*;
use crate::schema;

pub(super) fn files(files: &[(&str, &str)]) -> Result<Tree> {
    Tree::load(Path::new(files[0].0), &mut |path| {
        let path = if path.extension().is_none() {
            path.join("config.yaml")
        } else {
            path.to_owned()
        };
        let (_, source) = files
            .iter()
            .find(|(name, _)| Path::new(name) == path)
            .ok_or(Error::new("FileNotFound"))?;
        Ok(Source {
            label: path.display().to_string(),
            path,
            text: (*source).into(),
        })
    })
}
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
fn check(tree: &Tree) -> crate::check::Check {
    crate::check::check(Path::new("/home/config.yaml"), tree, |_| {
        Ok(Prompts {
            instructions: INSTRUCTIONS.to_owned(),
            compact: "Summarize.".to_owned(),
            shells: Default::default(),
            mcp: MCP.to_owned(),
            agent: AGENT.to_owned(),
            mounts: String::new(),
        })
    })
    .unwrap()
}
const INLINE: &str = "{id: m, provider: {endpoint: https://provider.invalid/x}}";

#[test]
fn records_are_closed_and_missing_and_unknown_fields_keep_their_lines() {
    for (body, line, reason) in [
        (
            "profiles:\n  a:\n    typo: true\n",
            3,
            "allowed fields: model, description, effort",
        ),
        (
            "profiles:\n  a: {}\n",
            2,
            "this profile names no model, and `default` names none either",
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n",
            4,
            "missing required field `provider`",
        ),
        (
            "profiles:\n  a:\n    model:\n      provider: {}\n",
            4,
            "missing required field `id`",
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      provider: {}\n",
            5,
            "missing required field `endpoint`",
        ),
        (
            "profiles:\n  a:\n    model:\n      id: m\n      misspelled: m\n",
            5,
            "allowed fields: id, provider",
        ),
    ] {
        let tree = files(&[("/home/config.yaml", body)]).unwrap();
        let error = parse(&tree, None).err().unwrap();
        assert_eq!(error.name(), "InvalidConfig", "{error}");
        let report = error.report(false);
        assert!(
            report.contains(&format!("line: {line}")) && report.contains(reason),
            "{report}"
        );
    }
    for (field, value, reason) in [
        (
            "policy",
            "{'a b': allow}",
            "allowed fields: SHELL, mcp, agent",
        ),
        (
            "tool_descriptions",
            "{other: x}",
            "allowed fields: mcp, agent",
        ),
        (
            "mcp",
            "[{server: {url: https://mcp.invalid, other: x}, name: remote}]",
            "allowed fields: command, url",
        ),
    ] {
        let body = format!("profiles:\n  a:\n    model: {INLINE}\n    {field}: {value}\n");
        let tree = files(&[("/home/config.yaml", &body)]).unwrap();
        let report = parse(&tree, None).err().unwrap().report(false);
        assert!(
            report.contains("line: 4") && report.contains(reason),
            "{report}"
        );
    }
}

#[test]
fn shells_are_tools_by_their_names_in_the_order_written() {
    let profile = |fields: &str| {
        let body = format!(
            "shells:\n  zsh: {{command: [zsh, -c]}}\n  bash: {{command: [bash, -c]}}\nprofiles:\n  a:\n    model: {INLINE}\n    {fields}\n  b:\n    model: {INLINE}\n"
        );
        let tree = files(&[("/home/config.yaml", &body)]).unwrap();

        parse(&tree, Some("a"))
    };
    let tools = |cfg: &Config| -> Vec<String> {
        let frame = crate::settings::frame(cfg, &[]);
        let names = frame
            .tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap());

        names.map(str::to_owned).collect()
    };

    // A profile that names none has the one of every default.
    let plain = profile("effort: low").unwrap();
    assert_eq!(
        plain.profile.shells,
        [crate::layer::ShellSpec::default_shell()]
    );
    assert_eq!(tools(&plain), ["shell"]);

    let fields = "shells: [shells/zsh, shells/bash]\n    \
                  policy: {bash: allow, db: deny}\n    \
                  agents: [b]";
    let cfg = profile(fields).unwrap();
    let names: Vec<_> = cfg
        .profile
        .shells
        .iter()
        .map(|shell| shell.name.as_str())
        .collect();

    assert_eq!(names, ["zsh", "bash"]);
    assert_eq!(tools(&cfg), ["zsh", "bash", "agent"]);
    assert_eq!(
        cfg.profile.shells[1].command.words(),
        ["bash".to_owned(), "-c".to_owned()]
    );

    // A rule may be of a shell the profile lacks: of an agent it starts.
    assert_eq!(
        cfg.profile.policy.json(),
        r#"{"bash": "allow", "db": "deny"}"#
    );

    // What `read` names is said by the first shell, and `agent` names it.
    let mut mounted = cfg.clone();
    mounted.prompts.mounts = "Mounts for `read` as MOUNT/PATH: docs.".into();
    let frame = crate::settings::frame(&mounted, &[]);
    let says = |tool: usize, text: &str| frame.tools[tool].to_string().contains(text);

    assert!(says(0, "Mounts for `read`") && !says(1, "Mounts for `read`"));
    assert!(says(2, "as zsh's `read`"));

    let many: Vec<String> = (0..17)
        .map(|n| format!("{{shell: shells/zsh, name: s{n}}}"))
        .collect();
    let many = format!("shells: [{}]", many.join(", "));

    // A profile may say it has none: then no tool is a shell.
    let none = profile("shells: []").unwrap();
    assert!(none.profile.shells.is_empty());
    assert!(crate::settings::frame(&none, &[]).tools.is_empty());

    for (fields, name) in [
        (many.as_str(), "InvalidConfig"),
        ("shells: [shells/zsh, shells/zsh]", "InvalidConfig"),
        ("shells: [shells/zsh, {shell: shells/zsh}]", "InvalidConfig"),
        ("shells: [{shell: {command: [sh]}}]", "InvalidConfig"),
        (
            "shells: [{shell: shells/zsh, name: mcp}]",
            "InvalidShellName",
        ),
        (
            "shells: [{shell: shells/zsh, name: agent}]",
            "InvalidShellName",
        ),
        (
            "shells: [{shell: shells/zsh, name: 'a b'}]",
            "InvalidShellName",
        ),
        ("tool_descriptions: {bash: bash.md}", "InvalidConfig"),
        ("shell: printf sh", "InvalidConfig"),
    ] {
        let error = profile(fields).err().unwrap();
        assert_eq!(error.name(), name, "{fields}: {error}");
    }
}

#[test]
fn a_profile_without_a_shell_says_what_load_reads_on_the_tool_that_has_it() {
    // `mcp` and `agent` read the mounts too, so a profile that offers no
    // shell says them on the first tool it does offer, and once.
    let body = format!(
        "servers: {{on: {{command: [cat]}}}}\nprofiles:\n  a:\n    model: {INLINE}\n    shells: []\n    mcp: [servers/on]\n    agents: [b]\n  b:\n    model: {INLINE}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let mut cfg = parse(&tree, Some("a")).unwrap();

    cfg.prompts.mounts = "Mounts for `read` as MOUNT/PATH: docs.\nSkills (read the file before a task it covers; paths inside one are relative to its directory):\n- docs/a/SKILL.md: Does a.".into();

    let frame = crate::settings::frame(&cfg, &[]);
    let names: Vec<_> = (frame.tools.iter())
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let says = |at: usize| frame.tools[at].to_string().contains("Mounts for `read`");

    assert_eq!(names, ["mcp", "agent"]);
    assert!(says(0) && !says(1), "{}", frame.tools[0]);
    // Without a shell, unreadable `/` and skills are not advertised.
    for tool in &frame.tools {
        let text = tool.to_string();
        assert!(!text.contains(crate::prompts::READABLE), "{text}");
        assert!(!text.contains("SKILL.md"), "{text}");
    }

    // Without `mcp` it is `agent`'s to say (mounts only, no skills or `/`).
    let body = format!(
        "profiles:\n  a:\n    model: {INLINE}\n    shells: []\n    agents: [b]\n  b:\n    model: {INLINE}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let mut cfg = parse(&tree, Some("a")).unwrap();

    cfg.prompts.mounts = "Mounts for `read` as MOUNT/PATH: docs.\nSkills (read the file before a task it covers; paths inside one are relative to its directory):\n- docs/a/SKILL.md: Does a.".into();

    let frame = crate::settings::frame(&cfg, &[]);

    assert_eq!(frame.tools.len(), 1);
    let agent_text = frame.tools[0].to_string();
    assert!(agent_text.contains("Mounts for `read`"), "{agent_text}");
    assert!(
        !agent_text.contains(crate::prompts::READABLE),
        "{agent_text}"
    );
    assert!(!agent_text.contains("SKILL.md"), "{agent_text}");

    // A profile with no tool at all has nothing to say them on.
    let body = format!("profiles:\n  a:\n    model: {INLINE}\n    shells: []\n");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let none = parse(&tree, Some("a")).unwrap();

    assert!(crate::settings::frame(&none, &[]).tools.is_empty());
}

#[test]
fn the_mounts_a_description_names_are_followed_by_what_this_session_may_read() {
    let body = format!("profiles:\n  a: {{model: {INLINE}}}\n");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let mut cfg = parse(&tree, None).unwrap();

    // A profile that mounts nothing has nothing to qualify.
    let plain = crate::settings::frame(&cfg, &[]);
    assert!(
        !plain.tools[0]
            .to_string()
            .contains(crate::prompts::READABLE)
    );

    cfg.prompts.mounts = "Mounts for `read` as MOUNT/PATH: docs.".into();
    let frame = crate::settings::frame(&cfg, &[]);
    let text = frame.tools[0]["description"].as_str().unwrap();

    assert!(
        text.contains("Mounts for `read` as MOUNT/PATH: docs."),
        "{text}"
    );
    assert!(text.contains(crate::prompts::READABLE), "{text}");
}

#[test]
fn inline_and_named_records_resolve_to_the_same_settings() {
    let body = format!(
        "providers: {{p: {{endpoint: https://provider.invalid/x}}}}\nmodels: {{m: {{id: m, provider: providers/p}}}}\npolicy: &policy {{shell: allow}}\ntools: &tools {{mcp: mcp.md}}\nprofiles:\n  a: {{model: models/m, policy: *policy, tool_descriptions: *tools}}\n  b: {{model: {INLINE}, policy: {{shell: allow}}, tool_descriptions: {{mcp: mcp.md}}}}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let a = parse(&tree, Some("a")).unwrap();
    let b = parse(&tree, Some("b")).unwrap();
    assert_eq!(a.profile.id, b.profile.id);
    assert_eq!(a.profile.endpoint, b.profile.endpoint);
    assert_eq!(a.profile.policy, b.profile.policy);
    assert_eq!(
        a.profile.tool_descriptions.mcp,
        b.profile.tool_descriptions.mcp
    );
    assert_eq!(a.profile.shells, b.profile.shells);
    assert_eq!(a.profile.max_running_agents.0, 32);
    assert_eq!(a.profile.retry_budget_s.0, 300);
    assert!(!a.profile.hidden);
}

#[test]
fn server_selections_name_present_servers_once_and_absent_servers_grant_nothing() {
    let body = format!(
        "servers: {{off: {{}}, on: {{command: [cat]}}}}\nprofiles:\n  a:\n    model: {INLINE}\n    mcp: [servers/off, {{server: servers/on, tools: [get_*, put], name: visible}}]\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    assert_eq!(cfg.profile.servers(), ["visible"]);
    assert_eq!(cfg.profile.mcp_servers.len(), 1);
    assert!(cfg.profile.shows("visible", "get_x"));
    assert!(cfg.profile.shows("visible", "put"));
    assert!(!cfg.profile.shows("visible", "delete"));
    for selection in [
        "[{server: {command: [cat]}}]",
        "[servers/on, {server: servers/on, name: on}]",
        "[{server: servers/on, name: 'bad name'}]",
        "[{server: {command: [cat], url: https://mcp.invalid}, name: both}]",
    ] {
        let body = format!(
            "servers: {{on: {{command: [cat]}}}}\nprofiles: {{a: {{model: {INLINE}, mcp: {selection}}}}}\n"
        );
        let tree = files(&[("/home/config.yaml", &body)]).unwrap();
        assert!(parse(&tree, None).is_err(), "{selection}");
    }
}

#[test]
fn agents_use_the_writing_files_names_and_report_cycles_without_recursion() {
    let root = format!(
        "profiles: {{home: {{model: {INLINE}, agents: [crew/lead]}}}}\ncrew: {{include: crew.yaml, with: {{m: {INLINE}}}}}\n"
    );
    let crew = "inputs: [m]\nprofiles: {lead: {model: m, agents: [helper]}}\nhelper: {model: m}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    let cfg = parse(&tree, Some("home")).unwrap();
    assert_eq!(cfg.profile.agents, ["crew/lead"]);
    assert_eq!(
        parse(&tree, Some("crew/lead")).unwrap().profile.agents,
        ["crew/helper"]
    );
    assert_eq!(parse(&tree, Some("crew/helper")).unwrap().profile.id, "m");
    let cycle = crew.replace("helper: {model: m}", "helper: {model: m, agents: [lead]}");
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", &cycle)]).unwrap();
    let error = parse(&tree, Some("home")).err().unwrap();
    assert_eq!(error.name(), "AgentCycle");
    assert!(error.report(false).contains("crew/helper"));
}

#[test]
fn case_s_inputs_and_replace_keep_the_givers_paths_and_confine_the_crew() {
    let root = format!(
        "models: {{strong: {INLINE}}}\nprofiles: {{home: {{model: models/strong, agents: [crew/lead]}}}}\ncrew: {{include: ../crew, with: {{strong: models/strong, extra: mine.md, servers/slack: {{}}}}}}\n"
    );
    let crew = "inputs: [strong, extra, servers/slack]\nprofiles:\n  lead:\n    model: strong\n    rules: [rules/lead.md, extra]\n    mcp: [servers/slack]\n";
    let tree = files(&[("/home/config.yaml", &root), ("/crew/config.yaml", crew)]).unwrap();
    let cfg = parse(&tree, Some("crew/lead")).unwrap();
    assert!(cfg.profile.mcp_servers.is_empty() && cfg.profile.mcp.is_empty());
    assert_eq!(
        cfg.profile.rules.unwrap(),
        ["/crew/rules/lead.md", "/home/mine.md"].map(std::path::PathBuf::from)
    );
    let escaping = crew.replace("rules/lead.md", "../secret.md");
    let tree = files(&[
        ("/home/config.yaml", &root),
        ("/crew/config.yaml", &escaping),
    ])
    .unwrap();
    assert_eq!(
        parse(&tree, Some("crew/lead")).err().unwrap().name(),
        "PathEscapes"
    );
}

#[test]
fn profile_selection_uses_the_root_default_then_the_only_listed_profile() {
    let body = format!(
        "models: {{m: {INLINE}}}\nprofiles: {{a: {{model: models/m}}, b: {{model: models/m}}}}\nchild: {{model: models/m}}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let error = parse(&tree, None).err().unwrap();
    assert_eq!(error.name(), "MissingProfile");
    assert!(error.report(false).contains("a, b"));
    assert_eq!(parse(&tree, Some("child")).unwrap().name, "child");
    assert_eq!(Config::offered(&tree).unwrap(), ["a", "b"]);
    let body = format!("default: b\n{body}");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    assert_eq!(parse(&tree, None).unwrap().name, "b");
    // A person is offered the default first.
    assert_eq!(Config::offered(&tree).unwrap(), ["b", "a"]);
    assert_eq!(parse(&tree, Some("a")).unwrap().name, "a");
}

#[test]
fn unsigned_typed_fields_deliver_the_unsigned_visitor_and_enforce_the_bound() {
    let tree = files(&[(
        "/home/config.yaml",
        "n: 42\nbad: -1\nbig: 18446744073709551615\n",
    )])
    .unwrap();
    let at = |name| tree.find(name).unwrap().unwrap().at;
    assert_eq!(tree.typed::<Int<1, 64>>(at("n")).unwrap(), Int(42));
    assert!(tree.typed::<Int<1, 64>>(at("bad")).is_err());
    assert_eq!(tree.typed::<u64>(at("big")).unwrap(), u64::MAX);
}

#[test]
fn the_manual_uses_the_readers_complete_field_tables() {
    let manual = manual();
    let page = crate::manual::man();
    for (_, fields) in schema::RECORDS {
        for field in *fields {
            assert!(manual.contains(&format!("| `{}` |", field.name)));
            assert!(manual.contains(field.doc));
            assert!(page.contains(&format!("\\fB{}\\fP", field.name)));
        }
    }
    assert!(!manual.contains("{{fields}}"));
}

#[test]
fn checking_aggregates_independent_failures_and_reads_unlisted_agents() {
    let body = format!(
        "profiles:\n  a: {{model: {INLINE}, agents: [helper]}}\n  b: {{model: {{id: MODEL, provider: {{endpoint: https://provider.invalid/x}}}}}}\nhelper: {{model: {INLINE}, shells: [{{shell: {{command: [sh]}}, name: mcp}}]}}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let error = crate::check::check(Path::new("/home/config.yaml"), &tree, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();
    let report = error.report(false);
    assert!(
        report.contains("model id") && report.contains("a shell's name is 1 to 64"),
        "{report}"
    );
}

#[test]
fn show_uses_effective_values_keeps_policy_order_and_redacts_remote_credentials() {
    let body = format!(
        "models: {{m: {{id: m, provider: {{endpoint: https://provider.invalid/x, headers: {{x-cmd-zdr: synthetic-zdr}}}}}}}}\nprofiles:\n  a:\n    model: models/m\n    policy: {{shell: {{'z.*': deny, 'a.*|z.*': allow}}}}\n    mcp: [{{name: remote, server: {{url: https://mcp.invalid, headers: {{Authorization: Bearer-private}}, credential_command: [vault]}}}}]\n"
    );
    // The credential modes deliberately conflict: first verify that validation
    // survives the schema, then inspect a single valid credential mode.
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    assert!(parse(&tree, None).is_err());
    let body = body.replace(", credential_command: [vault]", "");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    let shown = crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap();
    assert!(
        shown.contains("<redacted>")
            && !shown.contains("Bearer-private")
            && !shown.contains("synthetic-zdr")
            && shown.contains("x-cmd-zdr"),
        "{shown}"
    );
    assert!(
        shown.contains("# config.yaml:1") && shown.contains("# default"),
        "{shown}"
    );
    assert!(
        shown.find("z.*").unwrap() < shown.find("a.*|z.*").unwrap(),
        "{shown}"
    );
}

#[test]
fn deep_agent_graphs_use_heap_and_name_the_exact_cycle() {
    // Lookups scan their map, so the time grows with the square of this.
    const COUNT: usize = 1024;
    let mut body = format!("models: {{m: {INLINE}}}\nprofiles:\n");
    for at in 0..COUNT {
        let agents = if at + 1 == COUNT {
            "[]".into()
        } else {
            format!("[p{:04}]", at + 1)
        };
        body += &format!("  p{at:04}: {{model: models/m, agents: {agents}}}\n");
    }
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    assert!(parse(&tree, Some("p0000")).is_ok());
    let body = body.replace("agents: []", "agents: [p1021]");
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let error = parse(&tree, Some("p0000")).err().unwrap();
    assert_eq!(error.name(), "AgentCycle");
    assert!(
        error
            .report(false)
            .contains("profiles/p1021 -> profiles/p1022 -> profiles/p1023 -> profiles/p1021"),
        "{error}"
    );
}

#[test]
fn replacing_an_entry_has_no_field_fallback_and_uses_the_receivers_names() {
    let root = format!(
        "models: {{m: {INLINE}}}\ncrew: {{include: crew.yaml, replace: {{profiles/lead: {{model: models/m}}}}}}\n"
    );
    let crew = "profiles: {lead: {model: unknown, rules: [old.md], max_running_agents: 64}}\n";
    let tree = files(&[("/home/config.yaml", &root), ("/home/crew.yaml", crew)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    assert_eq!(cfg.name, "crew/lead");
    assert_eq!(cfg.profile.max_running_agents.0, 32);
    assert!(cfg.profile.rules.is_none());
}

#[test]
fn reading_one_profile_ignores_unrelated_mistakes_and_cycles() {
    let source = format!(
        "profiles:\n  good: {{model: {INLINE}}}\n  bad: {{typo: true}}\n  cycle: {{model: {INLINE}, agents: [cycle]}}\n"
    );
    let tree = files(&[("/home/config.yaml", &source)]).unwrap();
    assert!(parse(&tree, Some("good")).is_ok());
    assert!(parse(&tree, Some("bad")).is_err());
    assert_eq!(
        parse(&tree, Some("cycle")).err().unwrap().name(),
        "AgentCycle"
    );
}

#[test]
fn only_unknown_model_names_have_the_model_id_hint() {
    for (source, hint) in [
        ("profiles: {a: {model: missing}}".to_owned(), true),
        (
            format!("profiles: {{a: {{model: {INLINE}, agents: [missing]}}}}"),
            false,
        ),
    ] {
        let tree = files(&[("/home/config.yaml", &source)]).unwrap();
        let error = parse(&tree, None).err().unwrap();
        assert_eq!(error.name(), "UnknownName");
        assert_eq!(
            error
                .report(false)
                .contains("a model's id belongs under `id`"),
            hint
        );
    }
}

#[test]
fn show_keeps_origins_outside_the_roots_directory_full() {
    let root = "crew: {include: /foreign/crew.yaml}\n";
    let crew = format!("profiles: {{lead: {{model: {INLINE}, effort: high}}}}\n");
    let tree = files(&[("/home/config.yaml", root), ("/foreign/crew.yaml", &crew)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    let shown = crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap();
    assert!(shown.starts_with("# profile crew/lead of /home/config.yaml\nmodel:\n"));
    assert!(
        shown.contains("effort: \"high\"  # /foreign/crew.yaml:1\n"),
        "{shown}"
    );
}

#[test]
fn merged_profile_fields_keep_their_origins_and_explicit_fields_replace_whole() {
    let source = format!(
        "base: &base\n  effort: low\n  rules: [notes.md]\n  mcp: [missing]\nprofiles:\n  a: {{<<: *base, model: {INLINE}, mcp: []}}\n"
    );
    let tree = files(&[("/home/config.yaml", &source)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    assert!(cfg.profile.mcp.is_empty());
    assert_eq!(cfg.profile.rules, Some(vec!["/home/notes.md".into()]));
    let shown = crate::show::show(&cfg, &tree, |path| path.display().to_string()).unwrap();
    assert!(
        shown.contains("effort: \"low\"  # config.yaml:2\n"),
        "{shown}"
    );
    assert!(
        shown.contains("rules: [\"notes.md\"]  # config.yaml:3\n"),
        "{shown}"
    );
    assert!(shown.contains("id: \"m\"  # config.yaml:6\n"), "{shown}");
}

#[test]
fn merges_work_inside_includes_but_anchors_never_cross_files() {
    let root = "crew: {include: crew.yaml}\n";
    let crew = format!(
        "base: &base {{model: {INLINE}, effort: low}}\nprofiles: {{lead: {{<<: *base}}}}\n"
    );
    let tree = files(&[("/home/config.yaml", root), ("/home/crew.yaml", &crew)]).unwrap();
    assert_eq!(parse(&tree, None).unwrap().name, "crew/lead");

    for (root, crew, label) in [
        (
            "base: &base {}\ncrew: {include: crew.yaml}\n",
            "profiles: {lead: {<<: *base}}\n",
            "/home/crew.yaml",
        ),
        (
            "crew: {include: crew.yaml}\nprofiles: {lead: {<<: *base}}\n",
            "base: &base {}\n",
            "/home/config.yaml",
        ),
    ] {
        let error = files(&[("/home/config.yaml", root), ("/home/crew.yaml", crew)])
            .err()
            .unwrap();
        assert_eq!(error.name(), "UnknownAnchor");
        assert!(
            error.report(false).contains(&format!("path: {label}\n")),
            "{error}"
        );
    }
}

#[test]
fn merged_policy_rules_precede_written_rules_so_the_later_match_wins() {
    use lh_core::policy::{Action, Rules, Verdict};
    let source = format!(
        "rules: &rules {{'.*': deny, 'ls.*': allow}}\nprofiles: {{a: {{model: {INLINE}, policy: {{shell: {{<<: *rules, 'rm .*': ask}}}}}}}}\n"
    );
    let tree = files(&[("/home/config.yaml", &source)]).unwrap();
    let cfg = parse(&tree, None).unwrap();
    let rules = cfg.profile.policy.rules("shell");
    assert_eq!(
        Rules::verdict(rules.decide("rm x")),
        &Verdict::Action(Action::Ask)
    );
    assert_eq!(
        Rules::verdict(rules.decide("ls x")),
        &Verdict::Action(Action::Allow)
    );
    assert_eq!(
        Rules::verdict(rules.decide("pwd")),
        &Verdict::Action(Action::Deny)
    );
}

#[test]
fn a_parent_rule_of_a_shell_only_the_child_offers_resolves_for_the_child() {
    use lh_core::policy::{Action, Rules, Verdict};
    // A profile's rule may name a shell it lacks: it binds the agents it
    // starts, whose own profiles have that shell. The last rule wins.
    let body = format!(
        "shells:\n  db: {{command: [psql, -c]}}\nprofiles:\n  parent:\n    model: {INLINE}\n    agents: [child]\n    policy: {{db: {{'.*': [./bin/approve], 'select .*': allow}}}}\n  child:\n    model: {INLINE}\n    shells: [shells/db]\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    let parent = parse(&tree, Some("parent")).unwrap();
    let child = parse(&tree, Some("child")).unwrap();

    // The parent offers the child, and the shell of every default, not the
    // shell the rule is of.
    let names: Vec<_> = (crate::settings::frame(&parent, &[]).tools.iter())
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();

    assert_eq!(names, ["shell", "agent"]);

    let rules = parent.profile.policy.rules("db");
    assert_eq!(
        Rules::verdict(rules.decide("select 1")),
        &Verdict::Action(Action::Allow)
    );

    // A program rule of that shell resolves against the file that wrote it.
    let mut policy = parent.profile.policy.clone();
    let programs: Vec<_> = (policy.programs("db"))
        .map(|argv| argv.program.to_string_lossy().into_owned())
        .collect();

    assert_eq!(programs, ["/home/bin/approve"]);

    // The child offers the shell, and the file is one `lh config check` reads.
    let shells: Vec<_> = (child.profile.shells.iter())
        .map(|shell| shell.name.as_str())
        .collect();

    assert_eq!(shells, ["db"]);

    let checked = check(&tree);

    assert!(checked.errors.is_empty(), "{}", checked.report(false));
}

#[test]
fn show_path_values_share_origin_shortening_and_keep_outside_home_labels() {
    let source = "profiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid, ca_file: ca.pem}}\n    rules: [rules.md, /home/outside.md, /home/project-other/rule.md]\n    compact: [compact.md]\n    tool_descriptions: {mcp: /home/other.md}\n    mounts: {data: data}\n    mcp: [{name: local, server: {command: [./bin/mcp]}}]\n    shells: [{shell: {command: [./bin/sh, -c], description: shell.md}, name: shell}]\n    policy: {shell: [./bin/approve]}\n";
    let root = Path::new("/home/project/config.yaml");
    let tree = Tree::load(root, &mut |path| {
        Ok(Source {
            path: path.to_owned(),
            label: "~/project/config.yaml".into(),
            text: source.into(),
        })
    })
    .unwrap();
    let cfg = Config::parse(root, &tree, None, None, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();
    let shown = crate::show::show(&cfg, &tree, |path| {
        path.to_str().unwrap().replacen("/home/", "~/", 1)
    })
    .unwrap();
    for expected in [
        "rules: [\"rules.md\",\"~/outside.md\",\"~/project-other/rule.md\"]  # config.yaml:4",
        "compact: [\"compact.md\"]  # config.yaml:5",
        "\"mcp\":\"~/other.md\"",
        "mounts: {\"data\":\"data\"}  # config.yaml:7",
        "ca_file: \"ca.pem\"  # config.yaml:3",
        "\"command\":[\"bin/mcp\"]",
        "policy: {\"shell\": [\"bin/approve\"]}  # config.yaml:10",
        "shells: [{\"command\":[\"bin/sh\",\"-c\"],\"description\":\"shell.md\",\"input\":\"arg\",\"max_timeout_s\":86400,\"name\":\"shell\",\"output_bytes\":32768,\"timeout_s\":60}]  # config.yaml:9",
    ] {
        assert!(shown.contains(expected), "{expected}:\n{shown}");
    }
}

#[test]
fn check_flags_policy_tool_keys_absent_from_profile_and_reachable_agents() {
    // Dead tool key on a profile with default shell is flagged.
    let dead = format!(
        "profiles:\n  a:\n    model: {INLINE}\n    policy: {{shell: allow, mcp: ask, agent: allow, bogus: deny}}\n"
    );
    let tree = files(&[("/home/config.yaml", &dead)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    let report = checked.errors[0].report(false);
    assert_eq!(checked.errors[0].name(), "UnknownTool");
    assert!(
        report.contains("policy tool `bogus` on profile `a`"),
        "{report}"
    );
    assert!(report.contains("field `policy`"), "{report}");

    // Profile with `shells: []` flags `shell` in its policy too.
    let no_shells = format!(
        "profiles:\n  a:\n    model: {INLINE}\n    shells: []\n    policy: {{shell: allow}}\n"
    );
    let tree = files(&[("/home/config.yaml", &no_shells)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "UnknownTool");

    // Shell declared on a grandchild agent satisfies the parent's policy, while
    // an unrelated sibling's shell does not.
    let graph = format!(
        "shells:\n  db: {{command: [psql, -c]}}\n  other: {{command: [sh, -c]}}\nprofiles:\n  parent:\n    model: {INLINE}\n    agents: [child]\n    policy: {{db: allow, mcp: allow, agent: allow}}\n  child:\n    model: {INLINE}\n    agents: [grandchild]\n  grandchild:\n    model: {INLINE}\n    shells: [shells/db]\n  sibling:\n    model: {INLINE}\n    shells: [shells/other]\n    policy: {{db: deny}}\n"
    );
    let tree = files(&[("/home/config.yaml", &graph)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    let report = checked.errors[0].report(false);
    assert!(
        report.contains("policy tool `db` on profile `sibling`"),
        "{report}"
    );
}

#[test]
fn check_policy_tools_validates_shared_named_policy_against_union_and_deduplicates_errors() {
    // Shared named policy covering shells across two profiles passes with 0 errors.
    let shared_ok = format!(
        "shells:\n  db: {{command: [psql, -c]}}\npolicies:\n  shared: {{shell: allow, db: ask, mcp: allow, agent: allow}}\nprofiles:\n  coder:\n    model: {INLINE}\n    policy: policies/shared\n  dba:\n    model: {INLINE}\n    shells: [shells/db]\n    policy: policies/shared\n"
    );
    let tree = files(&[("/home/config.yaml", &shared_ok)]).unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));

    // A genuinely dead key in a shared named policy is reported once, not once per profile.
    let shared_dead = format!(
        "shells:\n  db: {{command: [psql, -c]}}\npolicies:\n  shared: {{shell: allow, db: ask, bogus: deny}}\nprofiles:\n  coder:\n    model: {INLINE}\n    policy: policies/shared\n  dba:\n    model: {INLINE}\n    shells: [shells/db]\n    policy: policies/shared\n"
    );
    let tree = files(&[("/home/config.yaml", &shared_dead)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "UnknownTool");
    assert!(
        checked.errors[0]
            .report(false)
            .contains("policy tool `bogus`")
    );
}

#[test]
fn check_policy_tools_handles_yaml_anchor_shared_policies_and_broken_child_agents() {
    // Two profiles sharing a policy via YAML anchor (&shared / *shared) share
    // the same source identity and validate against the union of their shells.
    let anchored_ok = format!(
        "shells:\n  db: {{command: [psql, -c]}}\npolicies:\n  base: &shared {{shell: allow, db: ask, mcp: allow, agent: allow}}\nprofiles:\n  coder:\n    model: {INLINE}\n    policy: *shared\n  dba:\n    model: {INLINE}\n    shells: [shells/db]\n    policy: *shared\n"
    );
    let tree = files(&[("/home/config.yaml", &anchored_ok)]).unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));

    // A dead tool key in an anchored policy is reported once across all profiles using it.
    let anchored_dead = format!(
        "shells:\n  db: {{command: [psql, -c]}}\npolicies:\n  base: &shared {{shell: allow, db: ask, ghost: deny}}\nprofiles:\n  coder:\n    model: {INLINE}\n    policy: *shared\n  dba:\n    model: {INLINE}\n    shells: [shells/db]\n    policy: *shared\n"
    );
    let tree = files(&[("/home/config.yaml", &anchored_dead)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "UnknownTool");

    // A broken child agent suppresses spurious UnknownTool errors on the parent.
    let broken_child = format!(
        "profiles:\n  parent:\n    model: {INLINE}\n    agents: [missing_child]\n    policy: {{db: allow}}\n"
    );
    let tree = files(&[("/home/config.yaml", &broken_child)]).unwrap();
    let checked = check(&tree);
    assert!(
        checked.errors.iter().all(|err| err.name() != "UnknownTool"),
        "{}",
        checked.report(false)
    );
}

#[test]
fn check_policy_tools_handles_yaml_merge_keys() {
    // Inherited keys via `<<: *shared` share the anchor key's source identity,
    // so `db` is validated against the union of profiles using `&shared`.
    let merged_ok = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  base: &shared {{shell: allow, db: ask, mcp: allow, agent: allow}}
profiles:
  coder:
    model: {INLINE}
    policy: {{<<: *shared, mcp: deny}}
  dba:
    model: {INLINE}
    shells: [shells/db]
    policy: *shared
"
    );
    let tree = files(&[("/home/config.yaml", &merged_ok)]).unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));

    // A dead key in `&shared` is reported once, and a locally written dead key
    // in the merging map is scoped to that profile.
    let merged_dead = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  base: &shared {{shell: allow, db: ask, ghost: deny}}
profiles:
  coder:
    model: {INLINE}
    policy: {{<<: *shared, typo: deny}}
  dba:
    model: {INLINE}
    shells: [shells/db]
    policy: *shared
"
    );
    let tree = files(&[("/home/config.yaml", &merged_dead)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 2, "{}", checked.report(false));
    let reports: Vec<_> = checked.errors.iter().map(|e| e.report(false)).collect();
    assert!(reports.iter().any(|r| r.contains("policy tool `ghost`")));
    assert!(
        reports
            .iter()
            .any(|r| r.contains("policy tool `typo` on profile `coder`")),
        "{reports:?}"
    );
}

#[test]
fn check_policy_tools_resolves_input_aliased_policies_in_defining_scope() {
    // Included file aliases a policy supplied via `with:`: its keys must keep
    // root.yaml's scope so shared-policy union groups `main` and `sub/helper`.
    let root_ok = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  shared: {{shell: allow, db: ask, mcp: allow, agent: allow}}
sub:
  include: sub.yaml
  with:
    pol: policies/shared
profiles:
  main:
    model: {INLINE}
    shells: [shells/db]
    policy: policies/shared
"
    );
    let sub_ok = format!(
        "inputs: [pol]
policies:
  alias: pol
profiles:
  helper:
    model: {INLINE}
    policy: policies/alias
"
    );
    let tree = files(&[("/home/config.yaml", &root_ok), ("/home/sub.yaml", &sub_ok)]).unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));

    // A dead tool key in `policies/shared` is reported once at `config.yaml`,
    // never duplicated or blamed on `sub.yaml`.
    let root_dead = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  shared: {{shell: allow, db: ask, ghost: deny}}
sub:
  include: sub.yaml
  with:
    pol: policies/shared
profiles:
  main:
    model: {INLINE}
    shells: [shells/db]
    policy: policies/shared
"
    );
    let tree = files(&[
        ("/home/config.yaml", &root_dead),
        ("/home/sub.yaml", &sub_ok),
    ])
    .unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    let report = checked.errors[0].report(false);
    assert!(report.contains("policy tool `ghost`"), "{report}");
    assert!(report.contains("config.yaml"), "{report}");
    assert!(!report.contains("sub.yaml"), "{report}");
}

#[test]
fn check_policy_tools_handles_broken_descendant_cycles_renamed_shells_and_duplicate_includes() {
    // Valid parent with a broken descendant suppresses spurious UnknownTool on parent.
    let broken_descendant = format!(
        "profiles:
  parent:
    model: {INLINE}
    agents: [child]
    policy: {{db: allow}}
  child:
    model: missing/model
"
    );
    let tree = files(&[("/home/config.yaml", &broken_descendant)]).unwrap();
    let checked = check(&tree);
    assert!(
        checked.errors.iter().all(|err| err.name() != "UnknownTool"),
        "{}",
        checked.report(false)
    );
    assert!(!checked.errors.is_empty());

    // Renamed shell entry validates against its visible `name`.
    let renamed_ok = format!(
        "shells:
  raw_sql: {{command: [psql, -c]}}
profiles:
  a:
    model: {INLINE}
    agents: [b]
    policy: {{db: allow}}
  b:
    model: {INLINE}
    shells:
      - {{shell: shells/raw_sql, name: db}}
"
    );
    let tree = files(&[("/home/config.yaml", &renamed_ok)]).unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));

    // Cyclic agent graphs terminate cleanly during policy-tool validation
    // (reporting only `AgentCycle`, not infinite recursion or spurious `UnknownTool`).
    let cyclic = format!(
        "shells:
  raw_sql: {{command: [psql, -c]}}
profiles:
  a:
    model: {INLINE}
    agents: [b]
    policy: {{db: allow}}
  b:
    model: {INLINE}
    agents: [a]
    shells:
      - {{shell: shells/raw_sql, name: db}}
"
    );
    let tree = files(&[("/home/config.yaml", &cyclic)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "AgentCycle");

    // Using the underlying entry key (`raw_sql`) instead of the visible `name` (`db`) is flagged.
    let wrong_key = format!(
        "shells:
  raw_sql: {{command: [psql, -c]}}
profiles:
  a:
    model: {INLINE}
    shells:
      - {{shell: shells/raw_sql, name: db}}
    policy: {{raw_sql: allow}}
"
    );
    let tree = files(&[("/home/config.yaml", &wrong_key)]).unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "UnknownTool");

    // Including the same file twice deduplicates dead policy keys to one error.
    let crew_dead = format!(
        "policies:
  shared: {{shell: allow, ghost: deny}}
profiles:
  lead:
    model: {INLINE}
    policy: policies/shared
"
    );
    let root_dup_dead = "a:
  include: crew.yaml
b:
  include: crew.yaml
";
    let tree = files(&[
        ("/home/config.yaml", root_dup_dead),
        ("/home/crew.yaml", &crew_dead),
    ])
    .unwrap();
    let checked = check(&tree);
    assert_eq!(checked.errors.len(), 1, "{}", checked.report(false));
    assert_eq!(checked.errors[0].name(), "UnknownTool");

    // Including a parameterized file twice unions shells across instances for
    // policy keys written once in that file.
    let crew_param = format!(
        "inputs: [sh]
policies:
  shared: {{db: allow}}
profiles:
  lead:
    model: {INLINE}
    shells: sh
    policy: policies/shared
"
    );
    let root_dup_param = "shells:
  db: {command: [psql, -c]}
a:
  include: crew.yaml
  with:
    sh: []
b:
  include: crew.yaml
  with:
    sh: [shells/db]
";
    let tree = files(&[
        ("/home/config.yaml", root_dup_param),
        ("/home/crew.yaml", &crew_param),
    ])
    .unwrap();
    let checked = check(&tree);
    assert!(checked.errors.is_empty(), "{}", checked.report(false));
}

#[test]
fn check_policy_tools_does_not_false_positive_when_sibling_profile_has_schema_errors() {
    // Mode A: sibling profile sharing `policies/shared` has an unrelated unknown field.
    let mode_a = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  shared: {{shell: allow, db: ask}}
profiles:
  coder:
    model: {INLINE}
    policy: policies/shared
  dba:
    model: {INLINE}
    typo_field: true
    shells: [shells/db]
    policy: policies/shared
"
    );
    let tree = files(&[("/home/config.yaml", &mode_a)]).unwrap();
    let checked = check(&tree);
    assert!(
        checked.errors.iter().all(|err| err.name() != "UnknownTool"),
        "{}",
        checked.report(false)
    );
    assert!(!checked.errors.is_empty());

    // Mode B: sibling profile merging `*shared` has an invalid policy tool key.
    let mode_b = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  base: &shared {{shell: allow, db: ask}}
profiles:
  coder:
    model: {INLINE}
    policy: *shared
  dba:
    model: {INLINE}
    shells: [shells/db]
    policy: {{<<: *shared, \"bad!\": deny}}
"
    );
    let tree = files(&[("/home/config.yaml", &mode_b)]).unwrap();
    let checked = check(&tree);
    assert!(
        checked.errors.iter().all(|err| err.name() != "UnknownTool"),
        "{}",
        checked.report(false)
    );
    assert!(!checked.errors.is_empty());

    // Mode C: a schema-broken parent reaching an unlisted agent that shares a
    // policy with a healthy profile still traverses the unlisted agent.
    let mode_c = format!(
        "shells:
  db: {{command: [psql, -c]}}
policies:
  shared: {{shell: allow, db: ask}}
unlisted_dba:
  model: {INLINE}
  shells: [shells/db]
  policy: policies/shared
profiles:
  coder:
    model: {INLINE}
    policy: policies/shared
  broken_parent:
    model: {INLINE}
    typo_field: true
    agents: [unlisted_dba]
"
    );
    let tree = files(&[("/home/config.yaml", &mode_c)]).unwrap();
    let checked = check(&tree);
    assert!(
        checked.errors.iter().all(|err| err.name() != "UnknownTool"),
        "{}",
        checked.report(false)
    );
    assert!(!checked.errors.is_empty());
}

#[test]
fn model_names_are_the_root_models_in_written_order() {
    let body = format!(
        "models: {{small: {INLINE}, big: {INLINE}}}\nprofiles: {{a: {{model: models/big}}}}\n"
    );
    let tree = files(&[("/home/config.yaml", &body)]).unwrap();
    assert_eq!(Config::model_names(&tree).unwrap(), ["small", "big"]);
}
