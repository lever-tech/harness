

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
    // The shown value names the writing file and line.
    let (_tmp, path) = dir(&profile(ssh));
    let shown = Config::show(&path, None).unwrap();
    assert!(shown.contains("config.yaml:1"), "{shown}");
    // The old launcher field is unknown.
    put(&path, profile(json!({"environment": ["/bin/sh", "-c"]})));
    fails(
        Config::load(&path, None),
        "InvalidConfig",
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
    assert_eq!(cfg.profile.mounts["skills"].dir, root);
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
    assert!(error.report(false).contains("field `rules`"), "{error}");
    assert!(error.report(false).contains(&shown), "{error}");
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
            lh_testkit::config(json!({"profiles": {"a": {
                "endpoint": "http://127.0.0.1:1/model", "model": "m", "shell": command,
                "command_timeout_s": 5
            }}})),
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
