use lh_core::argv::InputMode;

#[test]
fn a_profiles_shells_are_records_selected_by_name_and_shown_with_their_origin() {
    let specs = |cfg: Config| cfg.profile.shells.clone();
    let default = specs(config(profile(json!({}))).unwrap());
    assert_eq!(default, [lh_config::layer::ShellSpec::default_shell()]);

    // A profile keeps the records it selects, and two profiles keep two.
    let selected =
        json!({"shell": {"command": ["ssh", "-T", "box"], "input": "stdin"}, "name": "box"});
    let mut places = profile(json!({"shells": [selected]}));
    places["default"] = json!("a");
    let dev = json!({"shell": {"command": ["/bin/bash", "-c"]}, "name": "dev"});
    places["profiles"]["b"] = profile(json!({"shells": [dev]}))["profiles"]["a"].clone();
    let boxed = specs(config(places.clone()).unwrap());
    assert_eq!(boxed.len(), 1);
    assert_eq!(boxed[0].name, "box");
    assert_eq!(boxed[0].command.words(), ["ssh", "-T", "box"]);
    assert_eq!(boxed[0].input, InputMode::Stdin);
    let there = from_source(
        Path::new("/tmp/config.yaml"),
        Some("b"),
        places.to_string().into(),
    );
    assert_eq!(specs(there.unwrap())[0].name, "dev");

    // A record's command is its own: an empty one, or a name a tool cannot
    // carry, is refused where it is written.
    let empty = json!([{"shell": {"command": []}, "name": "sh"}]);
    fails(
        config(profile(json!({"shells": empty}))),
        "InvalidConfig",
        "InvalidArgv",
    );
    let reserved = json!([{"shell": {"command": ["/bin/sh", "-c"]}, "name": "mcp"}]);
    fails(
        config(profile(json!({"shells": reserved}))),
        "InvalidShellName",
        "a shell's name is 1 to 64",
    );
    // The lines the field used to hold are gone: a shell is a record now.
    let old = "\
profiles:
  a:
    model: {id: m, provider: {endpoint: http://127.0.0.1:1/model}}
    shells: {shell: \"printf '%s\\\\n' sh\"}
";
    fails(
        from_source(Path::new("/tmp/config.yaml"), None, old.into()),
        "InvalidConfig",
        "a list",
    );
    // The shown value names the writing file.
    let (_tmp, path) = dir(&places);
    let shown = Config::show(&path, None).unwrap();
    assert!(shown.contains("\"name\":\"box\""), "{shown}");
    assert!(shown.contains("# config.yaml:"), "{shown}");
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
    file["profiles"]["a"]["mounts"] = json!({"skills": "skills", "notes": "skills/notes"});
    file["profiles"]["a"]["private_mounts"] = json!({"private": "does-not-exist"});
    put(&path, &file);
    let cfg = Config::load(&path, None, None).unwrap();
    assert_eq!(cfg.profile.mounts["skills"].dir, root);
    let mounted = "Mounts for `read` as MOUNT/PATH: notes, skills.\n\
            Skills (read the file before a task it covers; paths inside one are relative to its directory):\n\
            - skills/a-plan/SKILL.md: Plans.\n\
            - skills/b-review/SKILL.md: Reviews a diff for bugs.\n\
            - skills/c-flat.md: Flat skill.";
    assert_eq!(cfg.prompts.mounts, mounted);
    let shell = &frame(&cfg, &[]).tools[0];
    let text = shell["description"].as_str().unwrap();
    assert!(text.contains(&format!("\n\n{mounted}\n\n")), "{text}");
    // Without mounts, the description is the built-in one.
    let plain = Config::load(&path, None, None).map(|mut cfg| {
        cfg.prompts.mounts.clear();
        frame(&cfg, &[]).tools[0].clone()
    });
    assert!(!plain.unwrap()["description"].to_string().contains("Mounts"));
    let mut refused = |mounts: Value, name: &str, text: &str| {
        file["profiles"]["a"]["mounts"] = mounts;
        put(&path, &file);
        let error = fails(Config::load(&path, None, None), name, text);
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
        Config::load(&path, None, None)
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
    boundary["profiles"]["a"]["mounts"] = json!({"many":"many"});
    put(&path, &boundary);
    assert_eq!(
        Config::load(&path, None, None).unwrap().prompts.mounts,
        "Mounts for `read` as MOUNT/PATH: many."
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
    file["profiles"]["a"]["mounts"] = json!({"skills":"skills"});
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
        Config::load(&path, None, None).unwrap().prompts.mounts,
        "Mounts for `read` as MOUNT/PATH: skills."
    );
    std::fs::create_dir(root.join("strict")).unwrap();
    for text in [
        "---\nname: Missing",
        "---\nname: No description\n---\n",
        "---\ndescription: No fence.\n---oops\n",
    ] {
        put(&root.join("strict/SKILL.md"), text);
        fails(
            Config::load(&path, None, None),
            "InvalidSkill",
            "strict/SKILL.md",
        );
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
        Config::load(&path, None, None)
            .unwrap()
            .prompts
            .mounts
            .contains("skills/boundary.md: Flat boundary.")
    );
}

#[test]
fn a_bad_rule_or_missing_file_names_where() {
    let mut file = profile(json!({}));
    file["profiles"]["a"]["policy"] = json!({"shell": {"git push": "deny", "ls (": "deny"}});
    let (tmp, path) = dir(&file);
    let shown = crate::error::home(&path);
    let error = Config::load(&path, None, None).err().unwrap();
    assert!(error.to_string().contains("InvalidRule"), "{error}");
    let many = (0..=lh_core::policy::RULES).map(|n| (format!("ls {n}"), json!("deny")));
    file["profiles"]["a"]["policy"] = json!({"shell": many.collect::<serde_json::Map<_, _>>()});
    put(&path, &file);
    let error = Config::load(&path, None, None).err().unwrap();
    assert!(error.to_string().contains("RuleLimit"), "{error}");
    file["profiles"]["a"]["policy"] = json!({"shell": "deny"});
    file["profiles"]["a"]["rules"] = json!(["gone.md"]);
    put(&path, &file);
    let gone = crate::error::home(&tmp.path().join("gone.md"));
    let error = fails(Config::load(&path, None, None), "FileNotFound", &gone);
    assert!(error.report(false).contains("field `rules`"), "{error}");
    assert!(error.report(false).contains(&shown), "{error}");
    assert!(
        error
            .facts()
            .contains(&lh_core::error::Fact::Os(libc::ENOENT))
    );
}
#[test]
fn a_shell_describes_itself_by_the_file_its_record_names() {
    let (tmp, path) = dir(&Value::Null);
    put(&tmp.path().join("sh.md"), "Runs the project's shell.\n");
    let described = json!([
        {"shell": {"command": ["/bin/sh", "-c"], "description": "sh.md"}, "name": "sh"}
    ]);
    put(&path, profile(json!({"shells": described})));
    let cfg = Config::load(&path, None, None).unwrap();
    assert_eq!(cfg.prompts.shells["sh"], "Runs the project's shell.\n");
    // A shell that names no file reads as the built-in description, which a
    // version brings anew.
    let plain = json!([{"shell": {"command": ["/bin/sh", "-c"]}, "name": "sh"}]);
    put(&path, profile(json!({"shells": plain})));
    assert!(
        Config::load(&path, None, None)
            .unwrap()
            .prompts
            .shells
            .is_empty()
    );
}

/// A config whose one profile `a` selects `values`'s shells, with `home` as
/// the `HOME` its directories read a leading `~` from.
fn with_home(home: &Path, values: Value) -> Config {
    let mut cfg = config(profile(values)).unwrap();
    let named = ("HOME".into(), home.as_os_str().to_owned());

    cfg.variables = Arc::new(Variables::new(vec![named]));

    cfg
}

/// The record of the shell `name` of `cfg`.
fn spec_of<'a>(cfg: &'a Config, name: &str) -> &'a lh_config::layer::ShellSpec {
    (cfg.profile.shells.iter())
        .find(|spec| spec.name == name)
        .expect("the profile's shell")
}

/// Whether `error` names the profile, the shell and the field a shell is
/// written in.
fn located(error: &Error, shell: &str) -> bool {
    let facts = error.facts();

    facts.contains(&lh_core::error::Fact::Field("shells"))
        && facts.contains(&lh_core::error::Fact::Detail("shell", shell.into()))
        && facts.contains(&lh_core::error::Fact::Detail("profile", "a".into()))
}

#[test]
fn a_shell_runs_where_its_target_says_and_a_relative_directory_from_the_session() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("work")).unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["/bin/sh", "-c"]}, "name": "sh"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "$PWD"}, "name": "here"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "work"}, "name": "work"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "~/work"}, "name": "home"},
        ]}),
    );
    let resolve = |name: &str, target: Option<&str>| {
        resolve_shell(&cfg, spec_of(&cfg, name), target, &root, None).unwrap()
    };
    // A shell that names no directory runs where the executor puts it.
    let plain = resolve("sh", None);
    assert_eq!(plain.launcher.words(), ["/bin/sh", "-c"]);
    assert_eq!(plain.cwd, None);
    // `$PWD` is where lh itself runs, and `cwd: $target` is where the target
    // runs: without an override the two agree.
    assert_eq!(resolve("here", None).cwd, Some(root.clone()));
    // A relative directory is read from where the session's shell runs, and
    // `~` from the home the configuration's variables name.
    assert_eq!(resolve("work", None).cwd, Some(root.join("work")));
    assert_eq!(resolve("home", None).cwd, Some(root.join("work")));
    // An override names the target for this session alone, and the directory
    // of a `$target` shell follows it.
    assert_eq!(resolve("here", Some("work")).cwd, Some(root.join("work")));
    // A `~` no variable names is no directory of this host.
    let mut bare = config(profile(json!({"shells": [
        {"shell": {"command": ["/bin/sh", "-c"], "cwd": "~/work"}, "name": "home"},
    ]})))
    .unwrap();
    bare.variables = Arc::new(Variables::new(Vec::new()));
    let error = resolve_shell(&bare, spec_of(&bare, "home"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "MissingHome");
    // Where the session already runs is what its relative directories read.
    let dot =
        json!({"shells": [{"shell": {"command": ["/bin/sh", "-c"], "cwd": "."}, "name": "dot"}]});
    let cfg = with_home(&root, dot);
    let later = resolve_shell(&cfg, spec_of(&cfg, "dot"), None, &root.join("work"), None);
    assert_eq!(later.unwrap().cwd, Some(root.join("work")));
}

#[test]
fn a_target_that_is_no_directory_here_still_names_what_the_command_runs_on() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["ssh", "-T", "$target"], "input": "stdin", "target": "box"}, "name": "box"},
            {"shell": {"command": ["docker", "exec", "$target", "sh"]}, "name": "docker"},
            {"shell": {"command": ["psql"], "cwd": "$target"}, "name": "db"},
        ]}),
    );
    // A host or a container holds none of this machine's directories: a shell
    // that names no directory resolves without the file system.
    let boxed = resolve_shell(&cfg, spec_of(&cfg, "box"), None, &root, None).unwrap();
    assert_eq!(boxed.launcher.words(), ["ssh", "-T", "box"]);
    assert_eq!(boxed.cwd, None);
    assert_eq!(boxed.input, InputMode::Stdin);
    // The override reaches a launcher word too, whole.
    let docker = resolve_shell(&cfg, spec_of(&cfg, "docker"), Some("app"), &root, None).unwrap();
    assert_eq!(docker.launcher.words(), ["docker", "exec", "app", "sh"]);
    // `cwd: $target` wants a target, and this record names none.
    let error = resolve_shell(&cfg, spec_of(&cfg, "db"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "MissingTarget");
    assert!(located(&error, "db"), "{error}");
    // A command naming the target without one is refused, not left as a word.
    let far = json!({"shells": [{"shell": {"command": ["ssh", "-T", "$target"]}, "name": "far"}]});
    let cfg = with_home(&root, far);
    let error = resolve_shell(&cfg, spec_of(&cfg, "far"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "MissingTarget");
    assert!(located(&error, "far"), "{error}");
}

#[test]
fn a_shell_running_where_its_target_does_gives_its_command_the_directory_resolved() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("work")).unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["docker", "exec", "$target", "sh"], "cwd": "$target", "target": "work"}, "name": "at"},
        ]}),
    );
    // The command runs in the directory the shell resolved, so its `$target`
    // word is that directory, not the record's text.
    let at = resolve_shell(&cfg, spec_of(&cfg, "at"), None, &root, None).unwrap();
    let work = root.join("work");
    assert_eq!(at.cwd, Some(work.clone()));
    let work = work.to_str().unwrap();
    assert_eq!(at.launcher.words(), ["docker", "exec", work, "sh"]);
    // A shell that names another directory runs the command there, and its
    // `$target` word stays what the record says.
    let elsewhere = json!({"shells": [
        {"shell": {"command": ["docker", "exec", "$target", "sh"], "cwd": "work", "target": "box"}, "name": "box"},
    ]});
    let cfg = with_home(&root, elsewhere);
    let boxed = resolve_shell(&cfg, spec_of(&cfg, "box"), None, &root, None).unwrap();
    assert_eq!(boxed.launcher.words(), ["docker", "exec", "box", "sh"]);
}

#[test]
fn a_directory_a_shell_cannot_reach_names_the_shell_and_the_field() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("file"), "text").unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "absent"}, "name": "gone"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "file"}, "name": "flat"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "$target"}, "name": "at"},
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "-"}, "name": "back"},
        ]}),
    );
    let error = resolve_shell(&cfg, spec_of(&cfg, "gone"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "FileNotFound");
    assert!(located(&error, "gone"), "{error}");
    assert!(
        error
            .facts()
            .contains(&lh_core::error::Fact::Path(crate::error::home(
                &root.join("absent")
            )))
    );
    let error = resolve_shell(&cfg, spec_of(&cfg, "flat"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "IoError");
    assert!(
        error
            .facts()
            .contains(&lh_core::error::Fact::Os(libc::ENOTDIR))
    );
    assert!(located(&error, "flat"), "{error}");
    // A target of `-` is the directory the shell ran in before, and one
    // session has none yet.
    let error = resolve_shell(&cfg, spec_of(&cfg, "back"), None, &root, None).unwrap_err();
    assert_eq!(error.name(), "MissingPrevious");
    assert!(located(&error, "back"), "{error}");
    let back = resolve_shell(
        &cfg,
        spec_of(&cfg, "back"),
        None,
        &root,
        Some(&root.join("file")),
    );
    assert_eq!(back.err().unwrap().name(), "IoError");
    let back = resolve_shell(&cfg, spec_of(&cfg, "back"), None, &root, Some(&root));
    assert_eq!(back.unwrap().cwd, Some(root.clone()));
}

#[test]
fn a_session_resolves_a_shell_by_its_name_where_it_already_runs() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("work")).unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "$PWD"}, "name": "here"},
            {"shell": {"command": ["ssh", "-T", "box"]}, "name": "box"},
        ]}),
    );
    // The session's own directory is what `$PWD` means, and where it began
    // until it has one.
    let moved = shell_for(&cfg, "here", None, Some(&root.join("work")), None, &root).unwrap();
    assert_eq!(moved.cwd, Some(root.join("work")));
    let began = shell_for(&cfg, "here", None, None, None, &root).unwrap();
    assert_eq!(began.cwd, Some(root.clone()));
    // An override names the target, and the directory it runs in follows.
    let over = shell_for(&cfg, "here", Some("work"), None, None, &root).unwrap();
    assert_eq!(over.cwd, Some(root.join("work")));
    // A name the profile has no shell of is no shell.
    let error = shell_for(&cfg, "sh", None, None, None, &root).unwrap_err();
    assert_eq!(error.name(), "UnknownShell");
    assert!(located(&error, "sh"), "{error}");
    // A shell whose record takes no target runs where it says: a where
    // named for it changes nothing, and is refused rather than recorded.
    assert!(!moves(spec_of(&cfg, "box")));
    let error = shell_for(&cfg, "box", Some("work"), None, None, &root).unwrap_err();
    assert_eq!(error.name(), "ShellUnchangeable");
    assert!(located(&error, "box"), "{error}");
    // The one that does take one runs there.
    assert!(moves(spec_of(&cfg, "here")));
    let moved = shell_for(&cfg, "here", Some("work"), None, None, &root).unwrap();
    assert_eq!(moved.cwd, Some(root.join("work")));
}

#[test]
fn a_sessions_shells_keep_what_it_has_and_an_override_names_one() {
    let tmp = tempdir();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("work")).unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    let cfg = with_home(
        &root,
        json!({"shells": [
            {"shell": {"command": ["/bin/sh", "-c"], "cwd": "$target", "target": "$PWD"}, "name": "sh"},
            {"shell": {"command": ["ssh", "-T", "$target"], "target": "box"}, "name": "box"},
        ]}),
    );
    // Each shell is the profile's, resolved where the session began.
    let all = shells(&cfg, &[], &[], &root).unwrap();
    assert_eq!(all[0].cwd, Some(root.clone()));
    assert_eq!(all[1].launcher.words(), ["ssh", "-T", "box"]);
    // A shell the session already has keeps what it had.
    let kept = [Shell {
        name: "sh".into(),
        launcher: Argv::try_from(vec!["/bin/sh".to_owned(), "-c".to_owned()]).unwrap(),
        cwd: Some(root.join("sub")),
        input: InputMode::Arg,
        env: BTreeMap::new(),
    }];
    let all = shells(&cfg, &kept, &[], &root).unwrap();
    assert_eq!(all[0].cwd, Some(root.join("sub")));
    assert_eq!(all[1].launcher.words(), ["ssh", "-T", "box"]);
    // An override names a shell by the name of its tool, and the last of two
    // says where it runs.
    let over = [(Some("sh".to_owned()), "work".to_owned())];
    assert_eq!(
        shells(&cfg, &kept, &over, &root).unwrap()[0].cwd,
        Some(root.join("work"))
    );
    let twice = [
        (Some("sh".to_owned()), "work".to_owned()),
        (Some("sh".to_owned()), "sub".to_owned()),
    ];
    assert_eq!(
        shells(&cfg, &kept, &twice, &root).unwrap()[0].cwd,
        Some(root.join("sub"))
    );
    // One that names none is the first shell's.
    let first = [(None, "sub".to_owned())];
    let all = shells(&cfg, &kept, &first, &root).unwrap();
    assert_eq!(all[0].cwd, Some(root.join("sub")));
    // A target an override names reaches the launcher of the shell it names.
    let retargeted = [(Some("box".to_owned()), "work".to_owned())];
    let all = shells(&cfg, &[], &retargeted, &root).unwrap();
    assert_eq!(all[1].launcher.words(), ["ssh", "-T", "work"]);
    // An override naming what the profile has no shell of is refused, and so
    // is the default shell of a profile that has none.
    let error = shells(
        &cfg,
        &[],
        &[(Some("gone".to_owned()), "work".to_owned())],
        &root,
    );
    assert_eq!(error.unwrap_err().name(), "UnknownShell");
    let none = with_home(&root, json!({"shells": []}));
    let error = shells(&none, &[], &[(None, "work".to_owned())], &root);
    let error = error.unwrap_err();
    assert_eq!(error.name(), "UnknownShell");
    assert!(located(&error, lh_core::argv::SHELL_NAME), "{error}");
}

#[test]
fn a_files_notify_and_keys_are_read_with_their_defaults() {
    let (_tmp, path) = dir(&json!({"notify": false, "keys": {"ctrl+n": "new"}}));
    let looks = Config::looks(&path).unwrap();
    assert!(!looks.notify);
    assert_eq!(
        looks.keys,
        BTreeMap::from([("ctrl+n".to_owned(), "new".to_owned())])
    );

    // A file that says nothing notifies and binds none.
    put(&path, json!({}));
    let looks = Config::looks(&path).unwrap();
    assert!(looks.notify);
    assert!(looks.keys.is_empty());
}

#[test]
fn a_shell_less_profile_skips_skill_scanning_and_only_lists_mounts() {
    let dir = tempdir();
    let docs = dir.path().join("docs");
    std::fs::create_dir_all(docs.join("broken")).unwrap();
    // Invalid skill front matter that would fail a profile with a shell.
    std::fs::write(docs.join("broken/SKILL.md"), "---\ndescription: []\n---\n").unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        format!(
            "profiles:\n  a:\n    model: {{id: m, provider: {{endpoint: https://provider.invalid/x}}}}\n    shells: []\n    mounts: {{docs: {}}}\n",
            docs.display()
        ),
    )
    .unwrap();

    let cfg = Config::load(&path, None, None).unwrap();
    assert_eq!(cfg.prompts.mounts, "Mounts for `read` as MOUNT/PATH: docs.");
}

#[test]
fn loaded_files_detects_edits_to_root_included_and_prompt_files() {
    let tmp = tempdir();
    let rules = tmp.path().join("rules.md");
    let sub = tmp.path().join("sub.yaml");
    let root = tmp.path().join("config.yaml");

    std::fs::write(&rules, "be brief").unwrap();
    std::fs::write(
        &sub,
        "provider:
  endpoint: http://127.0.0.1:9
  wire: chat_completions
  allow_http: true
model:
  provider: provider
  id: m1
",
    )
    .unwrap();
    std::fs::write(
        &root,
        "sub:
  include: ./sub.yaml
profiles:
  default:
    model: sub/model
    rules: [./rules.md]
",
    )
    .unwrap();

    let cfg = Config::load(&root, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Editing a prompt file referenced by the profile invalidates freshness.
    std::fs::write(&rules, "be brief and clear").unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&root, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Editing an included YAML file invalidates freshness.
    std::fs::write(
        &sub,
        "provider:
  endpoint: http://127.0.0.1:9
  wire: chat_completions
  allow_http: true
model:
  provider: provider
  id: m2-updated
",
    )
    .unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&root, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Editing the root config file invalidates freshness.
    std::fs::write(
        &root,
        "theme: dark
sub:
  include: ./sub.yaml
profiles:
  default:
    model: sub/model
    rules: [./rules.md]
",
    )
    .unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&root, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Deleting a tracked prompt file invalidates freshness.
    std::fs::remove_file(&rules).unwrap();
    assert!(cfg.loaded_files().changed());

    // Deleting a tracked included file invalidates freshness.
    std::fs::write(&rules, "restored").unwrap();
    let cfg = Config::load(&root, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());
    std::fs::remove_file(&sub).unwrap();
    assert!(cfg.loaded_files().changed());
}

#[test]
fn loaded_files_detects_symlink_retarget_and_mount_skill_changes() {
    let tmp = tempdir();
    let v1 = tmp.path().join("v1.yaml");
    let v2 = tmp.path().join("v2.yaml");
    let link = tmp.path().join("config.yaml");
    let skills = tmp.path().join("skills");
    std::fs::create_dir(&skills).unwrap();
    let skill = skills.join("alpha.md");
    std::fs::write(
        &skill,
        "---
description: alpha v1
---
body
",
    )
    .unwrap();

    let yaml = |model: &str| {
        format!(
            "provider:
  endpoint: http://127.0.0.1:9
  wire: chat_completions
  allow_http: true
model:
  provider: provider
  id: {model}
profiles:
  default:
    model: model
    mounts:
      skills: {}
",
            skills.display()
        )
    };
    std::fs::write(&v1, yaml("m1")).unwrap();
    std::fs::write(&v2, yaml("m2-retargeted")).unwrap();
    std::os::unix::fs::symlink(&v1, &link).unwrap();

    let cfg = Config::load(&link, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Editing a skill's description invalidates freshness.
    std::fs::write(
        &skill,
        "---
description: alpha v2 updated
---
body
",
    )
    .unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&link, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Adding a new skill file to a tracked mount directory invalidates freshness.
    let beta = skills.join("beta.md");
    std::fs::write(
        &beta,
        "---
description: beta skill
---
body
",
    )
    .unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&link, None, None).unwrap();
    assert!(!cfg.loaded_files().changed());

    // Retargeting the root config symlink invalidates freshness.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&v2, &link).unwrap();
    assert!(cfg.loaded_files().changed());
    let cfg = Config::load(&link, None, None).unwrap();
    assert_eq!(cfg.profile.id, "m2-retargeted");
    assert!(!cfg.loaded_files().changed());
}

#[test]
fn loaded_files_enforces_entry_limit_and_reports_changed_on_overflow() {
    let tmp = tempdir();
    let probe = tmp.path().join("probe");
    std::fs::write(&probe, "x").unwrap();
    let stamp = FileStamp::of(&probe).unwrap();

    let mut files = LoadedFiles::default();
    for i in 0..LOADED_FILES_LIMIT {
        files.insert(probe.with_file_name(format!("f-{i}")), stamp.clone());
    }
    assert_eq!(files.entries.len(), LOADED_FILES_LIMIT);
    assert!(!files.overflow);

    // Updating an existing key at the cap does not overflow.
    files.insert(probe.with_file_name("f-0"), stamp.clone());
    assert_eq!(files.entries.len(), LOADED_FILES_LIMIT);
    assert!(!files.overflow);

    // Inserting one more distinct key sets overflow and conservatively reports changed.
    files.insert(probe.with_file_name("overflow"), stamp);
    assert_eq!(files.entries.len(), LOADED_FILES_LIMIT);
    assert!(files.overflow);
    assert!(files.changed());
}
