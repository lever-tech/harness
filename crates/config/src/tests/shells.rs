//! Shells are first-class records, selected by a list, and a profile may
//! stay out of the listing.
use super::*;
use lh_core::argv::InputMode;

const INLINE: &str = "{id: m, provider: {endpoint: https://provider.invalid/x}}";

/// A file of `records` under `shells`, and one profile `a` selecting
/// `selection`, as the only file at `/tmp/config.yaml`.
fn parsed(records: &str, selection: &str) -> Result<Config> {
    let source = format!(
        "shells: {records}\nprofiles:\n  a:\n    model: {INLINE}\n    shells: {selection}\n"
    );

    load(None, source)
}

/// The tree of `source`, as the only file at `/tmp/config.yaml`.
fn tree_of(source: &str) -> Tree {
    Tree::load(Path::new("/tmp/config.yaml"), &mut |path| {
        Ok(Source {
            path: path.to_owned(),
            label: path.display().to_string(),
            text: source.into(),
        })
    })
    .unwrap()
}

/// The profiles of `tree`, with the built-in prompts.
fn parse(tree: &Tree, requested: Option<&str>) -> Result<Config> {
    Config::parse(Path::new("/tmp/config.yaml"), tree, requested, None, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
}

/// The names of `cfg`'s shells, in the order written.
fn names(cfg: &Config) -> Vec<&str> {
    (cfg.profile.shells.iter())
        .map(|shell| shell.name.as_str())
        .collect()
}

/// The properties of the tool at `index` of `cfg`'s frame.
fn properties(cfg: &Config, index: usize) -> Value {
    let frame = crate::settings::frame(cfg, &[]);

    frame.tools[index]["parameters"]["properties"].clone()
}

#[test]
fn a_profile_that_names_no_shells_has_the_one_of_every_default() {
    let cfg = ok(json!({}));
    let shell = &cfg.profile.shells[0];

    assert_eq!(names(&cfg), ["shell"]);
    assert_eq!(shell.command.words(), ["/bin/sh", "-c"]);
    assert_eq!(shell.cwd.as_deref(), Some("$target"));
    assert_eq!(shell.target.as_deref(), Some("$PWD"));
    assert_eq!(shell.input, InputMode::Arg);
    assert!(shell.env.is_empty());
    assert_eq!(shell.description, None);
    assert_eq!(shell.timeout_s.get(), 60);
    assert_eq!(shell.output_bytes.get(), 32768);
}

#[test]
fn a_shell_record_carries_its_command_and_every_limit() {
    let source = format!(
        "shells:\n  db:\n    command: [psql, -c]\n    cwd: /srv\n    target: main\n    input: stdin\n    env: {{PGDATABASE: main}}\n    description: db.md\n    timeout_s: 300\n    output_bytes: 4096\nprofiles:\n  a: {{model: {INLINE}, shells: [shells/db]}}\n"
    );
    let cfg = load(None, source).unwrap();
    let shell = &cfg.profile.shells[0];

    assert_eq!(shell.name, "db");
    assert_eq!(shell.command.words(), ["psql", "-c"]);
    assert_eq!(shell.cwd.as_deref(), Some("/srv"));
    assert_eq!(shell.target.as_deref(), Some("main"));
    assert_eq!(shell.input, InputMode::Stdin);
    assert_eq!(shell.env["PGDATABASE"], "main");
    assert_eq!(shell.description.as_deref(), Some(Path::new("/tmp/db.md")));
    assert_eq!(shell.timeout_s.get(), 300);
    assert_eq!(shell.output_bytes.get(), 4096);
}

#[test]
fn a_program_written_by_path_keeps_the_declaring_files_base() {
    let cfg = parsed("{}", "[{shell: {command: [./bin/sh, -c]}, name: sh}]").unwrap();

    assert_eq!(
        cfg.profile.shells[0].command.program(),
        Path::new("/tmp/bin/sh")
    );
}

#[test]
fn a_program_stays_inside_a_foreign_tree_and_a_selection_may_rename_and_retarget() {
    let root = "crew: {include: /foreign/crew.yaml}\n";
    let crew = format!(
        "profiles:\n  lead:\n    model: {INLINE}\n    shells: [{{shell: {{command: [../sh]}}, name: sh}}]\n"
    );
    let files = super::closed::files(&[("/home/config.yaml", root), ("/foreign/crew.yaml", &crew)]);
    let error = parse(&files.unwrap(), None).err().unwrap();

    assert_eq!(error.name(), "PathEscapes");

    let cfg = parsed(
        "{bash: {command: [bash, -c], target: box}, db: {command: [psql]}}",
        "[shells/bash, {shell: shells/db, name: store, target: /srv}]",
    )
    .unwrap();

    assert_eq!(names(&cfg), ["bash", "store"]);
    assert_eq!(cfg.profile.shells[0].target.as_deref(), Some("box"));
    assert_eq!(cfg.profile.shells[1].target.as_deref(), Some("/srv"));
    assert_eq!(cfg.profile.shells[1].command.words(), ["psql"]);
}

#[test]
fn a_shell_reads_its_command_where_its_input_word_says() {
    // `{input}` is a word of the argv, unless the shell reads its command on
    // stdin, where no word of it would be read.
    let cfg = parsed(
        "{}",
        "[{shell: {command: [ssh, -T, box, sh, -c, '{input}'], target: box}, name: box}]",
    )
    .unwrap();
    let shell = &cfg.profile.shells[0];
    assert_eq!(shell.input, InputMode::Arg);
    assert_eq!(shell.command.args()[4], lh_core::argv::INPUT);
}

#[test]
fn a_profile_may_say_it_has_no_shells() {
    let cfg = parsed("{}", "[]").unwrap();

    assert!(cfg.profile.shells.is_empty());
    assert!(crate::settings::frame(&cfg, &[]).tools.is_empty());
}

#[test]
fn invalid_shells_name_their_field() {
    let many: Vec<String> = (0..17)
        .map(|n| format!("{{shell: {{command: [sh]}}, name: s{n}}}"))
        .collect();
    let many = format!("[{}]", many.join(", "));
    let env: Vec<String> = (0..65).map(|n| format!("K{n}: v")).collect();
    let env = format!("{{{}}}", env.join(", "));
    let long = "c".repeat(4097);

    for (selection, name, reason) in [
        (
            "[{shell: {command: [sh]}, name: mcp}]",
            "InvalidShellName",
            "a shell's name is 1 to 64",
        ),
        (
            "[{shell: {command: [sh]}, name: 'a b'}]",
            "InvalidShellName",
            "a shell's name is 1 to 64",
        ),
        (
            "[{shell: {command: [sh]}, name: sh}, {shell: {command: [sh]}, name: sh}]",
            "InvalidConfig",
            "duplicate visible shell name",
        ),
        (
            "[{shell: {command: [sh]}}]",
            "InvalidConfig",
            "an inline shell requires name",
        ),
        (
            "[{shell: {command: []}, name: sh}]",
            "InvalidConfig",
            "InvalidArgv",
        ),
        (
            "[{shell: {command: [sh], input: command}, name: sh}]",
            "InvalidConfig",
            "unknown variant",
        ),
        (
            "[{shell: {command: [sh, -c, '{input}'], input: stdin}, name: sh}]",
            "InvalidConfig",
            "a shell reading its command on stdin holds no `{input}` word",
        ),
        (
            "[{shell: {command: [sh], cwd: ''}, name: sh}]",
            "InvalidConfig",
            "a shell's cwd is a path or `$target`",
        ),
        (
            "[{shell: {command: [sh], env: {'A=B': c}}, name: sh}]",
            "InvalidConfig",
            "a shell's env is at most 64 variables",
        ),
        (
            "[{shell: {command: [sh], timeout_s: 0}, name: sh}]",
            "InvalidConfig",
            "timeout_s must be 1 to 86400 when max_timeout_s is 86400",
        ),
        (
            "[{shell: {command: [sh], timeout_s: 120, max_timeout_s: 60}, name: sh}]",
            "InvalidConfig",
            "timeout_s must be 1 to 60 when max_timeout_s is 60",
        ),
        (
            "[{shell: {command: [sh], output_bytes: 1023}, name: sh}]",
            "InvalidConfig",
            "a whole number in 1024..=1048576",
        ),
        (
            "[{shell: {command: [sh], unknown: 1}, name: sh}]",
            "InvalidConfig",
            "unknown field `unknown`",
        ),
    ] {
        let error = parsed("{}", selection).err().unwrap();
        assert_eq!(error.name(), name, "{selection}: {error}");
        assert!(error.report(false).contains(reason), "{selection}: {error}");
    }

    let error = parsed("{}", &many).err().unwrap();
    assert!(error.report(false).contains("at most 16 shells"), "{error}");

    let error = parsed(
        "{}",
        &format!("[{{shell: {{command: [sh], env: {env}}}, name: sh}}]"),
    )
    .err()
    .unwrap();
    assert!(
        error
            .report(false)
            .contains("a shell's env is at most 64 variables"),
        "{error}"
    );

    let error = parsed(
        "{}",
        &format!("[{{shell: {{command: [sh], cwd: '{long}'}}, name: sh}}]"),
    )
    .err()
    .unwrap();
    assert!(
        error.report(false).contains("4096 bytes without NUL"),
        "{error}"
    );
}

#[test]
fn a_profile_no_longer_sets_its_shells_limits() {
    for field in ["command_output_bytes", "command_timeout_s"] {
        let error = failure(profile(json!({field: 4096})));
        assert_eq!(error.name(), "InvalidConfig", "{field}");
        assert!(error.report(false).contains("unknown field"), "{error}");
    }
}

#[test]
fn a_hidden_profile_is_offered_nowhere_and_reachable_by_name_and_agents() {
    let source = format!(
        "profiles:\n  a: {{model: {INLINE}}}\n  b: {{model: {INLINE}, hidden: true}}\n  c: {{model: {INLINE}, agents: [b]}}\n"
    );
    let tree = tree_of(&source);

    // The listing leaves it out, and so does the only-listed-profile rule.
    assert_eq!(Config::names(&tree).unwrap(), ["a", "c"]);
    assert_eq!(Config::offered(&tree).unwrap(), ["a", "c"]);

    // Its name reaches it, short or as an entry path, and so does an edge.
    assert_eq!(parse(&tree, Some("b")).unwrap().name, "b");
    assert_eq!(parse(&tree, Some("profiles/b")).unwrap().name, "b");
    assert_eq!(parse(&tree, Some("c")).unwrap().profile.agents, ["b"]);
    assert_eq!(
        Config::names(&tree).unwrap(),
        ["a", "c"],
        "an agent edge lists nothing"
    );

    // With no listed profile there is none to take.
    let only = format!("profiles:\n  h: {{model: {INLINE}, hidden: true}}\n");
    let error = parse(&tree_of(&only), None).err().unwrap();
    assert_eq!(error.name(), "MissingProfile");
}

#[test]
fn a_hidden_profile_is_checked_as_any_other() {
    let source = format!(
        "profiles:\n  a: {{model: {INLINE}}}\n  b: {{model: {INLINE}, hidden: true, shells: [{{shell: {{command: [sh]}}, name: mcp}}]}}\n"
    );
    let tree = tree_of(&source);
    let check = crate::check::check(Path::new("/tmp/config.yaml"), &tree, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();
    let report = check.report(false);

    assert_eq!(check.errors.len(), 1);
    assert!(report.contains("a shell's name is 1 to 64"), "{report}");
    assert!(report.contains("Checked 2 profiles (1 listed)"), "{report}");

    let clean =
        format!("profiles:\n  a: {{model: {INLINE}}}\n  b: {{model: {INLINE}, hidden: true}}\n");
    let tree = tree_of(&clean);
    let check = crate::check::check(Path::new("/tmp/config.yaml"), &tree, |_| {
        Ok(Prompts {
            compact: "Summarize.".into(),
            ..Default::default()
        })
    })
    .unwrap();

    assert_eq!(check.errors.len(), 0, "{}", check.report(false));
    assert!(
        check
            .report(false)
            .contains("Checked 2 profiles (1 listed)")
    );
}

#[test]
fn a_shell_reading_its_command_from_stdin_keeps_read_for_bare_reads() {
    let cfg = parsed(
        "{db: {command: [psql], input: stdin}, sh: {command: [sh, -c]}}",
        "[shells/db, shells/sh]",
    )
    .unwrap();
    let stdin = properties(&cfg, 0);
    let arg = properties(&cfg, 1);

    let stdin_read = stdin["read"]["description"].as_str().unwrap();
    let arg_read = arg["read"]["description"].as_str().unwrap();
    assert!(stdin_read.contains("Without command only"), "{stdin_read}");
    assert!(!stdin_read.contains("With command: stdin"), "{stdin_read}");
    assert!(
        arg_read.contains("With command: that command's stdin"),
        "{arg_read}"
    );
    for field in ["command", "read", "store", "timeout"] {
        assert!(stdin.get(field).is_some(), "{field}: {stdin}");
    }
}

#[test]
fn a_profile_description_is_optional_bounded_one_line_and_collected_for_agents() {
    let source = format!(
        "profiles:\n  lead:\n    model: {INLINE}\n    description: >\n      Coordinates\n      reviewers.\n    agents: [fast, plain]\n  fast:\n    model: {INLINE}\n    description: Quick triage model\n  plain:\n    model: {INLINE}\n"
    );
    let tree = tree_of(&source);
    let lead = parse(&tree, Some("lead")).unwrap();

    assert_eq!(
        lead.profile.description.as_deref(),
        Some("Coordinates reviewers.")
    );
    assert_eq!(
        lead.profile
            .agent_descriptions
            .get("fast")
            .map(String::as_str),
        Some("Quick triage model")
    );
    assert!(!lead.profile.agent_descriptions.contains_key("plain"));

    let shown = crate::show::show(&lead, &tree, |p| p.display().to_string()).unwrap();
    assert!(
        shown.contains(r#"description: "Coordinates reviewers.""#),
        "{shown}"
    );
    let plain = parse(&tree, Some("plain")).unwrap();
    let plain_shown = crate::show::show(&plain, &tree, |p| p.display().to_string()).unwrap();
    assert!(!plain_shown.contains("description:"), "{plain_shown}");

    let mut bad_agents = lead.clone();
    bad_agents
        .profile
        .agent_descriptions
        .insert("fast".into(), "line\u{2028}break".into());
    assert_eq!(bad_agents.validate().unwrap_err().name(), "InvalidConfig");

    let long = "x".repeat(lh_core::text::DESCRIPTION_LIMIT + 1);
    for bad in [
        "description: ''".to_owned(),
        "description: '   '".to_owned(),
        format!("description: '{long}'"),
        "description: \"bad\u{202e}bidi\"".to_owned(),
        "description: 42".to_owned(),
    ] {
        let source = format!("profiles:\n  a: {{model: {INLINE}, {bad}}}\n");
        let error = load(None, source)
            .err()
            .unwrap_or_else(|| panic!("expected error for {bad}"));
        assert_eq!(error.name(), "InvalidConfig", "{bad}: {error}");
    }
}

#[test]
fn the_default_file_reads_as_a_profile_with_the_one_shell() {
    let value = crate::layer::DEFAULT;
    let tree = super::closed::files(&[("/home/config.yaml", value)]).unwrap();
    let cfg =
        crate::settings::Config::parse(Path::new("/home/config.yaml"), &tree, None, None, |_| {
            Ok(Prompts {
                compact: "Summarize.".into(),
                ..Default::default()
            })
        })
        .unwrap();

    assert_eq!(
        cfg.profile.shells,
        [crate::layer::ShellSpec::default_shell()]
    );
    assert!(!cfg.profile.hidden);
    assert_eq!(cfg.profile.tool_descriptions.mcp, None);
}

#[test]
fn a_stdin_only_shell_carries_mounts_uses_stdin_prompt_and_agent_points_to_it() {
    let source = format!(
        "shells:\n  db: {{command: [psql], input: stdin}}\nprofiles:\n  a:\n    model: {INLINE}\n    shells: [shells/db]\n    agents: [b]\n  b: {{model: {INLINE}}}\n"
    );
    let mut cfg = load(Some("a"), source).unwrap();
    cfg.prompts.mounts =
        "Mounts for `read` as MOUNT/PATH: docs.\nSkills:\n- docs/s/SKILL.md: S.".into();

    let frame = crate::settings::frame(&cfg, &[]);
    assert_eq!(frame.tools.len(), 2);
    let db = &frame.tools[0];
    let agent = &frame.tools[1];

    let db_desc = db["description"].as_str().unwrap();
    assert!(
        db_desc.contains("Mounts for `read` as MOUNT/PATH: docs."),
        "{db_desc}"
    );
    assert!(db_desc.contains("SKILL.md"), "{db_desc}");
    assert!(db_desc.contains(crate::prompts::READABLE), "{db_desc}");
    assert!(
        !db_desc.contains("stdin is empty unless `read` is set"),
        "{db_desc}"
    );
    assert!(
        db_desc.contains("do not combine `command` with `read`"),
        "{db_desc}"
    );

    let agent_attach = agent["parameters"]["properties"]["attach"]["description"]
        .as_str()
        .unwrap();
    assert_eq!(
        agent_attach,
        "For send: Appended to the prompt; as db's `read`."
    );
}

#[test]
fn shell_timeouts_support_configurable_max_and_zero_for_indefinite() {
    let loaded = load(
        None,
        format!(
            "shells:\n  long:\n    command: [sh, -c]\n    timeout_s: 0\n    max_timeout_s: 0\n  bounded:\n    command: [sh, -c]\n    timeout_s: 30\n    max_timeout_s: 300\nprofiles:\n  a: {{model: {INLINE}, shells: [shells/long, shells/bounded]}}\n"
        ),
    )
    .unwrap();
    assert_eq!(loaded.profile.shells[0].timeout_s.get(), 0);
    assert_eq!(loaded.profile.shells[0].max_timeout_s.get(), 0);
    assert_eq!(loaded.profile.shells[1].timeout_s.get(), 30);
    assert_eq!(loaded.profile.shells[1].max_timeout_s.get(), 300);

    let frame = crate::settings::frame(&loaded, &[]);
    let long_timeout = &frame.tools[0]["parameters"]["properties"]["timeout"];
    assert_eq!(long_timeout["minimum"], 0);
    assert!(long_timeout.get("maximum").is_none());
    assert!(
        long_timeout["description"]
            .as_str()
            .unwrap()
            .contains("default no limit")
    );

    let bounded_timeout = &frame.tools[1]["parameters"]["properties"]["timeout"];
    assert_eq!(bounded_timeout["minimum"], 1);
    assert_eq!(bounded_timeout["maximum"], 300);
    assert!(
        bounded_timeout["description"]
            .as_str()
            .unwrap()
            .contains("default 30")
    );
}

#[test]
fn meter_is_off_by_default_and_supports_template_and_command() {
    let plain = load(None, format!("profiles:\n  a: {{model: {INLINE}}}\n")).unwrap();
    assert!(plain.profile.meter.is_none());

    let configured = load(
        None,
        format!(
            "profiles:\n  a:\n    model: {INLINE}\n    meter:\n      template: \"[m] {{tool}} #{{calls}}\"\n      command: [/bin/sh, -c, \"cat\"]\n      timeout_s: 5\n      max_bytes: 256\n"
        ),
    )
    .unwrap();
    let meter = configured.profile.meter.as_ref().unwrap();
    assert_eq!(meter.template.as_deref(), Some("[m] {tool} #{calls}"));
    assert_eq!(
        meter.command.as_ref().unwrap().words(),
        ["/bin/sh", "-c", "cat"]
    );
    assert_eq!(meter.timeout_s.get(), 5);
    assert_eq!(meter.max_bytes.get(), 256);

    let empty = load(
        None,
        format!("profiles:\n  a:\n    model: {INLINE}\n    meter: {{}}\n"),
    )
    .err()
    .unwrap();
    assert_eq!(empty.name(), "InvalidConfig");
    assert!(empty.report(false).contains("template, command, or both"));
}
