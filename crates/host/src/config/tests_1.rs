#[test]
fn tracing_defaults_off_null_inherits_only_booleans_load_and_show_names_the_winning_layer() {
    let (_tmp, path) = dir(&Value::Null);
    let (t, f, n) = (Some(json!(true)), Some(json!(false)), Some(Value::Null));
    for (file_value, profile_value, expected, source) in [
        (None, None, false, "default"),
        (f.clone(), None, false, "file"),
        (t.clone(), None, true, "file"),
        (None, f.clone(), false, "profile"),
        (None, t.clone(), true, "profile"),
        (f.clone(), f.clone(), false, "profile"),
        (f.clone(), t.clone(), true, "profile"),
        (t.clone(), f.clone(), false, "profile"),
        (t.clone(), t.clone(), true, "profile"),
        // A null inherits the file or the built-in default.
        (n.clone(), n.clone(), false, "default"),
        (f.clone(), n.clone(), false, "file"),
        (t.clone(), n.clone(), true, "file"),
    ] {
        let mut file = profile(json!({}));
        if let Some(value) = &file_value {
            file["tracing"] = value.clone();
        }
        if let Some(value) = profile_value {
            file["profiles"]["a"]["tracing"] = value;
        }
        put(&path, &file);
        assert_eq!(
            Config::load(&path, None).unwrap().file.tracing,
            expected,
            "{file}"
        );
        let in_file = file_value.and_then(|v| v.as_bool()).unwrap_or(false);
        assert_eq!(Config::file(&path).unwrap().tracing, in_file, "{file}");
        let shown = Config::show(&path, None).unwrap();
        let line = format!("\n    tracing: {expected}  # {source}\n");
        assert!(shown.contains(&line), "{line}{shown}");
    }
    let values = [
        json!("true"),
        json!("false"),
        json!(0),
        json!(1),
        json!(1.5),
        json!([]),
        json!({}),
    ];
    for value in values {
        for in_profile in [false, true] {
            let mut file = profile(json!({}));
            let layer = if in_profile {
                &mut file["profiles"]["a"]
            } else {
                &mut file
            };
            layer["tracing"] = value.clone();
            put(&path, &file);
            fails(
                Config::load(&path, None),
                "InvalidYaml",
                "expected a boolean",
            );
        }
    }
}

#[test]
fn an_included_file_applies_beneath_the_one_that_names_it() {
    let (tmp, path) = dir(&Value::Null);
    put(
        &tmp.path().join("shared.yaml"),
        "command_timeout_s: 7\nnotify: false\n",
    );
    let file = "\
include: [shared.yaml]
default: a
command_timeout_s: 90
profiles:
  a:
    endpoint: https://provider.invalid/x
    model: m
";
    put(&path, file);
    let cfg = Config::load(&path, None).unwrap();
    assert_eq!(
        cfg.file.command_timeout_s.0, 90,
        "the file wins over its include"
    );
    assert!(!cfg.ui.notify, "the include applies");
    // A file it includes may not include: one level, so no cycle.
    put(&tmp.path().join("deep.yaml"), "include: [shared.yaml]\n");
    put(&path, "include: [deep.yaml]\n");
    fails(Config::load(&path, None), "NestedInclude", "deep.yaml");
}

#[test]
fn transport_needs_no_profile() {
    let (tmp, path) = dir(&json!({"ca_file": "ca.pem", "proxy_env": true, "profiles": {}}));
    let file = Config::file(&path).unwrap();
    assert_eq!(file.ca_file, Some(tmp.path().join("ca.pem")));
    assert!(file.proxy_env);
}

#[test]
fn a_profiles_shell_is_a_command_kept_as_written() {
    let shell = |cfg: Config| cfg.profile.shell.clone();
    let default = shell(config(profile(json!({}))).unwrap());
    assert_eq!(default, "printf '%s\\n' env -C \"$PWD\" bash -c");
    // A profile's wins whole, and two profiles keep two.
    let ssh = json!({"shell": "printf '%s\\n' ssh -T box"});
    let mut places = profile(ssh.clone());
    places["default"] = json!("a");
    places["profiles"]["b"] = profile(json!({"shell": "./pick"}))["profiles"]["a"].clone();
    assert_eq!(
        shell(config(places.clone()).unwrap()),
        "printf '%s\\n' ssh -T box"
    );
    let there = from_source(
        Path::new("/tmp/config.yaml"),
        Some("b"),
        places.to_string().into(),
    );
    assert_eq!(shell(there.unwrap()), "./pick");
    let long = "a".repeat(4097);
    for bad in ["", " \n", "a\0b", &long] {
        fails(
            config(profile(json!({"shell": bad}))),
            "InvalidConfig",
            "field `shell`",
        );
    }
    // A file-level shell is refused, since a session starts through one
    // profile's: in `run`'s load path and in a command's alike.
    let mut file = profile(json!({}));
    file["shell"] = json!("printf '%s\\n' ssh -T box");
    let field = "field `shell`";
    fails(config(file.clone()), "InvalidConfig", field);
    let (tmp, path) = dir(&file);
    fails(Config::load(&path, None), "InvalidConfig", field);
    fails(Config::file(&path), "InvalidConfig", field);
    // `config show` names the profile as where the shell came from.
    let own = tmp.path().join("own.yaml");
    put(&own, profile(ssh));
    let shown = Config::show(&own, None).unwrap();
    let line = shown.lines().find(|line| line.contains("shell: "));
    assert!(line.unwrap_or_default().ends_with("# profile"), "{shown}");
    // The old launcher field is unknown.
    put(&path, profile(json!({"environment": ["/bin/sh", "-c"]})));
    fails(
        Config::load(&path, None),
        "InvalidYaml",
        "unknown field `environment`",
    );
}

#[test]
fn xdg_paths_win_over_home_relative_values_are_ignored_and_state_needs_no_config() {
    let path = |p: &str| Some(PathBuf::from(p));
    let paths = Paths::from(path("/xdg/config"), path("relative"), path("/home/t")).unwrap();
    assert_eq!(paths.config, Path::new("/xdg/config/lh/config.yaml"));
    assert_eq!(
        paths.sessions,
        Path::new("/home/t/.local/state/lh/sessions")
    );
    assert_eq!(paths.auth, Path::new("/home/t/.local/state/lh/chatgpt"));
    let paths = Paths::from(None, None, path("/home/t")).unwrap();
    assert_eq!(paths.config, Path::new("/home/t/.config/lh/config.yaml"));
    assert!(Paths::from(None, None, path("relative")).is_err());
    assert!(Paths::from(path("/c"), None, None).is_err());
    let state = |state, home| state_root_from(state, home).map_err(|e| e.name());
    assert_eq!(state(path("/xdg/state"), None), Ok("/xdg/state/lh".into()));
    assert_eq!(
        state(path("/xdg/state"), path("relative")),
        Ok("/xdg/state/lh".into())
    );
    assert_eq!(
        state(path("relative"), path("/home/t")),
        Ok("/home/t/.local/state/lh".into())
    );
    for root in [None, path("relative")] {
        assert_eq!(state(root, None), Err("StatePathUnavailable"));
    }
    assert_eq!(
        Paths::from(None, path("/xdg/state"), None)
            .unwrap_err()
            .name(),
        "ConfigPathUnavailable",
        "ordinary full discovery still requires a config location"
    );
}

#[test]
fn a_mistake_names_the_file_and_quotes_its_line() {
    let (_tmp, path) = dir(&Value::Null);
    let shown = crate::error::home(&path);
    for (body, reason, line) in [
        ("\"version\": 1", "unknown field `version`", 3),
        (
            "\"command_output_bytes\": 17",
            "integer `17`, expected a whole number in 1024..=1048576",
            3,
        ),
        // A duplicate is the map's mistake, not the line's.
        ("\"profiles\": {}, \"profiles\": {}", "duplicate entry", 2),
        // The old name of `secondary` is no alias.
        (
            "\"profiles\": {\"a\": {\"colors\": {\"gray\": 8}}}",
            "unknown field `gray`",
            3,
        ),
    ] {
        put(&path, format!("# the old format\n{{\n  {body}\n}}\n"));
        let place = format!("\n  path: {shown}\n  line: {line}, column ");
        let report = fails(Config::load(&path, None), "InvalidYaml", &place).report(false);
        let head = report.lines().next().unwrap();
        assert!(head.starts_with("InvalidYaml: ") && head.contains(reason));
        assert!(report.contains(&format!("\n  {line} | ")), "{report}");
    }
}

#[test]
fn mcp_servers_are_checked_as_the_file_loads() {
    let (tmp, path) = dir(&Value::Null);
    let load = |servers: &Value, mcp: Value| {
        let mut file = profile(json!({"mcp": mcp}));
        file["mcp_servers"] = servers.clone();
        put(&path, &file);
        Config::load(&path, None)
    };
    let head = |result: Result<Config>, reason: &str| {
        let report = fails(result, "InvalidYaml", "").report(false);
        assert!(report.lines().next().unwrap().contains(reason), "{report}");
        report
    };
    // A program with a slash is the config's; one without, `PATH`'s.
    let servers = json!({

        "files": {"command": ["./bin/files", "--root", "."]},
        "git_2": {"command": ["git-mcp"]},
    });
    let cfg = load(&servers, json!(["files"])).unwrap();
    let lh_config::layer::McpTransport::Stdio(files) = &cfg.file.mcp_servers["files"].transport
    else {
        panic!("stdio fixture");
    };
    assert_eq!(files.program, tmp.path().join("bin/files"));
    assert_eq!(files.args, ["--root", "."]);
    assert_eq!(
        match &cfg.file.mcp_servers["git_2"].transport {
            lh_config::layer::McpTransport::Stdio(command) => &command.program,
            _ => panic!("stdio fixture"),
        },
        Path::new("git-mcp")
    );
    assert_eq!(cfg.profile.mcp.len(), 1);
    // Without `mcp`, a profile has no server.
    let mut file = profile(json!({}));
    file["mcp_servers"] = servers.clone();
    put(&path, &file);
    assert!(Config::load(&path, None).unwrap().profile.mcp.is_empty());
    // A bad name, command, or field quotes its line.
    for (servers, reason) in [
        (json!({"a b": {"command": ["x"]}}), "InvalidServerName"),
        (
            json!({&"a".repeat(65): {"command": ["x"]}}),
            "InvalidServerName",
        ),
        (json!({"a": {"command": []}}), "InvalidArgv"),
        (json!({"a": {"command": [""]}}), "InvalidArgv"),
        (json!({"a": {"command": "x"}}), "expected a sequence"),
        (
            json!({"a": {"command": ["x"], "deny": []}}),
            "unknown field `deny`",
        ),
        (
            json!({"a": {"command": ["x"], "env": ["A"]}}),
            "unknown field `env`",
        ),
    ] {
        let report = head(load(&servers, json!([])), reason);
        assert!(report.contains("\n  1 | {"), "{report}");
    }
    // A profile names only servers the file has, each once.
    fails(
        load(&servers, json!(["files", "nope"])),
        "UnknownServer",
        "server: nope",
    );
    fails(
        load(&servers, json!(["files", "files"])),
        "InvalidConfig",
        "",
    );
    // `SERVER` is `SERVER *`.
    fails(
        load(&servers, json!(["files *", "files"])),
        "InvalidConfig",
        "",
    );
    // A bad entry quotes its line.
    for (entry, reason) in [
        ("files  x", "InvalidToolPattern"),
        ("files x y", "InvalidToolPattern"),
        ("a,b x", "InvalidServerName"),
        ("", "InvalidServerName"),
    ] {
        head(load(&servers, json!([entry])), reason);
    }
    // Entries for one server add up.
    let cfg = load(&servers, json!(["files get_*", "git_2", "files put"])).unwrap();
    let profile = &cfg.profile;
    assert_eq!(profile.servers(), ["files", "git_2"]);
    let shown = [("files", "get_x"), ("files", "put"), ("git_2", "any")];
    assert!(
        shown
            .iter()
            .all(|(server, tool)| profile.shows(server, tool))
    );
    let hidden = [("files", "put_x"), ("files", "ge"), ("other", "get_x")];
    assert!(
        !hidden
            .iter()
            .any(|(server, tool)| profile.shows(server, tool))
    );
}

#[test]
fn invocation_variables_start_as_host_bytes_and_clones_share_the_snapshot() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let mut cfg = config(profile(json!({}))).unwrap();
    let current: BTreeMap<_, _> = std::env::vars_os().collect();
    let captured: BTreeMap<_, _> = cfg.variables.iter().cloned().collect();
    assert_eq!(captured, current);
    let bytes = OsString::from_vec(vec![b'v', 0xff]);
    cfg.variables = Arc::new(Variables::new(vec![("NON_UTF8".into(), bytes.clone())]));
    let mut cloned = cfg.clone();
    assert!(Arc::ptr_eq(&cfg.variables, &cloned.variables));
    assert_eq!(cloned.variables.as_slice()[0].1, bytes);
    cloned.variables = Arc::new(Variables::new(Vec::new()));
    assert_eq!(cfg.variables.as_slice().len(), 1);
}

#[test]
fn mounts_list_their_skills_and_refuse_what_they_cannot_bound() {
    let (tmp, path) = dir(&Value::Null);
    let root = tmp.path().join("skills");
    let skill = |name: &str, text: &str| {
        std::fs::create_dir_all(root.join(name)).unwrap();
        put(&root.join(name).join("SKILL.md"), text);
    };
    skill(
        "b-review",
        "---\nname: b-review\ndescription: >\n  Reviews a diff\n  for bugs.\n---\nBody.\n",
    );
    skill("a-plan", "\u{feff}---\r\ndescription: Plans.\r\n---\r\n");
    // A directory without `SKILL.md`, or a file, is no skill.
    std::fs::create_dir_all(root.join("notes")).unwrap();
    put(&root.join("README.md"), "not a skill");
    put(
        &root.join("c-flat.md"),
        "---\nname: flat\nlicense: MIT\nallowed-tools: [shell]\ndisable-model-invocation: true\ndescription: Flat skill.\n---\nBody.",
    );
    put(
        &root.join("plain.md"),
        "---\nname: plain\n---\nNo description.",
    );
    let mut file = profile(json!({}));
    // A user-only mount is not even scanned: neither invalid skills nor a missing
    // directory in one prevents loading this configuration.
    file["mounts"] = json!({"skills": "skills", "notes": "skills/notes",
            "private": {"dir": "does-not-exist", "model": "none"}});
    put(&path, &file);
    let cfg = Config::load(&path, None).unwrap();
    assert_eq!(cfg.file.mounts["skills"].dir, root);
    let mounted = "Mounts for `load` as MOUNT/PATH: notes, skills.\n\
            Skills (load the file before a task it covers; paths inside one are relative to its directory):\n\
            - skills/a-plan/SKILL.md: Plans.\n\
            - skills/b-review/SKILL.md: Reviews a diff for bugs.\n\
            - skills/c-flat.md: Flat skill.";
    assert_eq!(cfg.prompts.mounts, mounted);
    let shell = &frame(&cfg, &[]).tools[0];
    let text = shell["description"].as_str().unwrap();
    assert!(text.contains(&format!("\n\n{mounted}\n\n")), "{text}");
    // Without mounts, the description is the built-in one.
    let plain = Config::load(&path, None).map(|mut cfg| {
        cfg.prompts.mounts.clear();
        frame(&cfg, &[]).tools[0].clone()
    });
    assert!(!plain.unwrap()["description"].to_string().contains("Mounts"));
    let mut refused = |mounts: Value, name: &str, text: &str| {
        file["mounts"] = mounts;
        put(&path, &file);
        let error = fails(Config::load(&path, None), name, text);
        assert!(error.report(false).contains("field `mounts`"), "{error}");
    };
    refused(json!({"a b": "skills"}), "InvalidMountName", "");
    refused(json!({"gone": "gone"}), "FileNotFound", "gone");
    for description in ["", "[]", "null", "' '"] {
        // Empty / non-string descriptions are invalid in either layout.
        put(
            &root.join("bad.md"),
            format!("---\ndescription: {description}\n---\n"),
        );
        refused(json!({"skills": "skills"}), "InvalidSkill", "bad.md");
    }
    put(
        &root.join("bad.md"),
        format!("---\ndescription: {}\n---\n", "d".repeat(1025)),
    );
    refused(json!({"skills": "skills"}), "InvalidSkill", "bad.md");
    std::fs::remove_file(root.join("bad.md")).unwrap();
    // A `SKILL.md` that describes nothing, or too much, is refused.
    skill("c-bare", "Just a body.\n");
    refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");
    let long = format!("---\ndescription: {}\n---\n", "d".repeat(1025));
    skill("c-bare", &long);
    refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");
    // A whole closing fence may end exactly at the 8 KiB read boundary.
    let prefix = "---\ndescription: At the boundary.\npadding: ";
    let tail = "\n---";
    let head = format!(
        "{prefix}{}{tail}",
        "x".repeat(prompts::SKILL_HEAD - prefix.len() - tail.len())
    );
    assert_eq!(head.len(), prompts::SKILL_HEAD);
    skill("c-bare", &head);
    assert!(
        Config::load(&path, None)
            .unwrap()
            .prompts
            .mounts
            .contains("At the boundary.")
    );
    // Only its first 8 KiB are read for the front matter.
    let deep = format!("---\ndescription: D.\nx: {}\n---\n", "x".repeat(8 * 1024));
    skill("c-bare", &deep);
    refused(json!({"skills": "skills"}), "InvalidSkill", "c-bare");

    std::fs::remove_dir_all(root.join("c-bare")).unwrap();
    // Past 64 KiB of listing, or 4096 entries, nothing is left out: the
    // configuration is refused.
    let wide = tmp.path().join("wide");
    for n in 0..64 {
        let dir = wide.join(format!("s{n:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("---\ndescription: {}\n---\n", "w".repeat(1024));
        put(&dir.join("SKILL.md"), text);
    }
    refused(json!({"wide": "wide"}), "SkillLimit", "");
    let many = tmp.path().join("many");
    std::fs::create_dir_all(&many).unwrap();
    for n in 0..crate::mounts::ENTRY_LIMIT {
        std::fs::File::create(many.join(n.to_string())).unwrap();
    }
    let mut boundary = profile(json!({}));
    boundary["mounts"] = json!({"many":"many"});
    put(&path, &boundary);
    assert_eq!(
        Config::load(&path, None).unwrap().prompts.mounts,
        "Mounts for `load` as MOUNT/PATH: many."
    );
    std::fs::File::create(many.join("overflow")).unwrap();
    refused(json!({"many": "many"}), "MountLimit", "many");
}

#[test]
fn flat_files_without_descriptions_are_not_skills_but_directories_stay_strict() {
    let (tmp, path) = dir(&Value::Null);
    let root = tmp.path().join("skills");
    std::fs::create_dir(&root).unwrap();
    let mut file = profile(json!({}));
    file["mounts"] = json!({"skills":"skills"});
    put(&path, &file);
    for (n, text) in [
        "---",
        "---\nname: Unclosed",
        "---\nname: No description\n---\n",
        "---\ndescription: Missing fence.\n---oops\n",
        "---oops\ndescription: Not front matter.\n---\n",
    ]
    .iter()
    .enumerate()
    {
        put(&root.join(format!("plain{n}.md")), text);
    }
    assert_eq!(
        Config::load(&path, None).unwrap().prompts.mounts,
        "Mounts for `load` as MOUNT/PATH: skills."
    );
    std::fs::create_dir(root.join("strict")).unwrap();
    for text in [
        "---\nname: Missing",
        "---\nname: No description\n---\n",
        "---\ndescription: No fence.\n---oops\n",
    ] {
        put(&root.join("strict/SKILL.md"), text);
        fails(Config::load(&path, None), "InvalidSkill", "strict/SKILL.md");
    }
    let prefix = "---\ndescription: Flat boundary.\npadding: ";
    let tail = "\n---";
    let head = format!(
        "{prefix}{}{tail}",
        "x".repeat(prompts::SKILL_HEAD - prefix.len() - tail.len())
    );
    std::fs::remove_dir_all(root.join("strict")).unwrap();
    put(&root.join("boundary.md"), &head);
    assert!(
        Config::load(&path, None)
            .unwrap()
            .prompts
            .mounts
            .contains("skills/boundary.md: Flat boundary.")
    );
}

#[test]
fn a_bad_rule_or_missing_file_names_where() {
    let mut file = profile(json!({}));
    file["policy"] = json!({"shell": {"git push": "deny", "ls (": "deny"}});
    let (tmp, path) = dir(&file);
    let shown = crate::error::home(&path);
    let error = Config::load(&path, None).err().unwrap();
    assert!(error.to_string().contains("InvalidRule"), "{error}");
    let many = (0..=lh_core::policy::RULES).map(|n| (format!("ls {n}"), json!("deny")));
    file["policy"] = json!({"shell": many.collect::<serde_json::Map<_, _>>()});
    put(&path, &file);
    let error = Config::load(&path, None).err().unwrap();
    assert!(error.to_string().contains("RuleLimit"), "{error}");
    file["policy"] = json!({"shell": "deny"});
    file["profiles"]["a"]["rules"] = json!(["gone.md"]);
    put(&path, &file);
    let gone = crate::error::home(&tmp.path().join("gone.md"));
    let error = fails(Config::load(&path, None), "FileNotFound", &gone);
    let field = format!("in: field `rules` of {shown}");
    assert!(error.report(false).contains(&field), "{error}");
    assert!(
        error
            .facts()
            .contains(&lh_core::error::Fact::Os(libc::ENOENT))
    );
}
#[test]
fn shell_words_use_the_requested_directory_and_failures_name_the_field() {
    let tmp = tempdir();
    let path = tmp.path().join("config.json");
    let write = |command: &str| {
        lh_testkit::write(
            &path,
            json!({"profiles": {"a": {
                "endpoint": "http://127.0.0.1:1/model", "model": "m", "shell": command,
                "command_timeout_s": 5
            }}}),
        );
    };
    let clock = Clock::test(None);
    write("printf '%s\n' env -C \"$PWD\" 'a b'");
    let cfg = Config::load(&path, None).unwrap();
    let argv = shell(&cfg, tmp.path(), &clock).unwrap();
    assert_eq!(
        argv.words(),
        ["env", "-C", tmp.path().to_str().unwrap(), "a b"]
    );
    for bad in ["exit 3", "true", "printf '%s\n' ./relative -c"] {
        write(bad);
        let cfg = Config::load(&path, None).unwrap();
        let error = shell(&cfg, tmp.path(), &clock).unwrap_err();
        assert!(
            error
                .facts()
                .contains(&lh_core::error::Fact::Field("shell")),
            "{bad}: {error}"
        );
    }
}
