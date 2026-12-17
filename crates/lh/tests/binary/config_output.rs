//! Exact configuration diagnostics and inspection text from the built binary.
use lh_testkit::{TempDir, output, tempdir};
use std::{fs, path::Path, process::Output};

fn put(root: &Path, name: &str, text: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn config(source: &str) -> TempDir {
    let root = tempdir();
    put(root.path(), "config.yaml", source);
    root
}

fn run(root: &Path, args: &[&str]) -> Output {
    output(lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), root).args(args))
}

fn text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn error(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn check_prints_separate_ordinary_errors_then_summary() {
    let root =
        config("profiles:\n  first:\n    model: {}\n  second:\n    model: {id: m, provider: {}}\n");
    let first = "lh: InvalidConfig: missing required field `provider`\n  path: ~/config.yaml\n  line: 3, column 12\n";
    let second = "lh: InvalidConfig: missing required field `endpoint`\n  path: ~/config.yaml\n  line: 5, column 30\n";
    for (profile, expected) in [("first", first), ("second", second)] {
        let shown = run(
            root.path(),
            &[
                "config",
                "show",
                "--config",
                "config.yaml",
                "--profile",
                profile,
            ],
        );
        assert_eq!(shown.status.code(), Some(1));
        assert_eq!(error(&shown), expected);
        assert_eq!(text(&shown), "");
    }
    let checked = run(root.path(), &["config", "check", "--config", "config.yaml"]);
    assert_eq!(checked.status.code(), Some(1));
    assert_eq!(error(&checked), "");
    assert_eq!(
        text(&checked),
        format!("{first}\n{second}\nChecked 2 profiles (2 listed): 2 errors.\n")
    );
}

const DEFAULTS: &str = r#"compact_reserve: 32000  # default
compaction: {"keep_user_tokens":0,"mask_outputs":false,"summary_model":null,"tail_tokens":8000}  # default
max_running_agents: 32  # default
retry_budget_s: 300  # default
"#;

/// The one shell of a profile that names none, as `show` prints it: its
/// record, with every field the default gives it.
const SHELLS: &str = r#"shells: [{"command":["/bin/sh","-c"],"cwd":"$target","input":"arg","max_timeout_s":86400,"name":"shell","output_bytes":32768,"target":"$PWD","timeout_s":60}]  # default"#;

#[test]
fn show_reads_only_reachable_profiles_and_shows_absence_home_paths_and_defaults() {
    let root = config(
        "models: {m: {id: m, provider: {endpoint: https://provider.invalid}}}\nprofiles:\n  typo: {typo: true}\ncrew: {include: crew, with: {m: models/m, servers/slack: {}}}\n",
    );
    put(
        root.path(),
        "crew/config.yaml",
        "inputs: [m, servers/slack]\nprofiles:\n  lead: {model: m, rules: [rules.md], mcp: [servers/slack], agents: [worker]}\nworker: {model: m}\n",
    );
    put(root.path(), "crew/rules.md", "Crew instructions.");
    let shown = run(
        root.path(),
        &[
            "config",
            "show",
            "--config",
            "config.yaml",
            "--profile",
            "crew/lead",
        ],
    );
    assert_eq!(shown.status.code(), Some(0), "{shown:?}");
    assert_eq!(error(&shown), "");
    let expected = r#"# profile crew/lead of ~/config.yaml
model:
  id: "m"  # config.yaml:1
  provider:
    endpoint: "https://provider.invalid"  # config.yaml:1
    wire: "chat_completions"  # default
    allow_http: false  # default
    proxy_env: false  # default
rules: ["crew/rules.md"]  # crew/config.yaml:3
hidden: false  # default
agents: ["crew/worker"]  # crew/config.yaml:3
"#;
    assert_eq!(
        text(&shown),
        format!(
            "{expected}{DEFAULTS}# servers/slack: absent\n{SHELLS}\npolicy: {{\"agent\": \"allow\"}}  # default\n"
        )
    );
}

/// Every line of `show` that writes `field` at `indent` columns deep.
fn field_lines<'a>(shown: &'a str, indent: usize, field: &str) -> Vec<&'a str> {
    let prefix = format!("{}{field}:", " ".repeat(indent));

    (shown.lines())
        .filter(|line| line.starts_with(&prefix))
        .collect()
}

#[test]
fn show_names_how_a_provider_and_a_model_bill_wherever_the_file_says() {
    let root = config(concat!(
        "providers:\n",
        "  plan: {endpoint: https://plan.invalid/v1, billing: plan}\n",
        "  tokens: {endpoint: https://tokens.invalid/v1}\n",
        "models:\n",
        "  inherited: {id: i, provider: providers/plan}\n",
        "  own: {id: o, provider: providers/tokens, billing: metered}\n",
        "profiles:\n",
        "  inherited: {model: models/inherited}\n",
        "  own: {model: models/own}\n",
    ));
    let show = |profile: &str| {
        let shown = run(
            root.path(),
            &[
                "config",
                "show",
                "--config",
                "config.yaml",
                "--profile",
                profile,
            ],
        );
        assert_eq!(shown.status.code(), Some(0), "{shown:?}");
        assert_eq!(error(&shown), "");
        text(&shown)
    };

    // A provider that bills by plan says so under the model it serves, and
    // the model that leaves billing to it says nothing of its own.
    let inherited = show("inherited");
    assert!(
        field_lines(&inherited, 2, "billing").is_empty(),
        "{inherited}"
    );
    assert_eq!(
        field_lines(&inherited, 4, "billing"),
        ["    billing: \"plan\"  # config.yaml:2"],
        "{inherited}"
    );

    // A model that bills differently from its provider says so itself.
    let own = show("own");
    assert_eq!(
        field_lines(&own, 2, "billing"),
        ["  billing: \"metered\"  # config.yaml:6"],
        "{own}"
    );
    assert!(field_lines(&own, 4, "billing").is_empty(), "{own}");
}

#[test]
fn show_redacts_the_values_of_a_shells_environment() {
    let root = config(
        "shells:\n  db: {command: [psql], env: {PGPASSWORD: hunter2, PGDATABASE: main}}\nprofiles:\n  a:\n    model: {id: m, provider: {endpoint: https://provider.invalid}}\n    shells: [shells/db]\n",
    );
    let shown = run(root.path(), &["config", "show", "--config", "config.yaml"]);
    assert_eq!(shown.status.code(), Some(0), "{shown:?}");
    assert_eq!(error(&shown), "");

    // A variable may hold a key: every value is withheld, and the names stay.
    let printed = text(&shown);
    let env = r#""env":{"PGDATABASE":"<redacted>","PGPASSWORD":"<redacted>"}"#;
    assert!(printed.contains(env), "{printed}");
    assert!(
        !printed.contains("hunter2") && !printed.contains("main"),
        "{printed}"
    );
}

#[test]
fn a_missing_default_configuration_has_one_message_once() {
    let root = tempdir();
    for args in [
        vec!["config", "show"],
        vec!["config", "check"],
        vec!["run", "--session", "new", "--prompt", "go"],
    ] {
        let missing = run(root.path(), &args);
        assert_eq!(missing.status.code(), Some(1));
        assert_eq!(text(&missing), "");
        assert_eq!(
            error(&missing),
            "lh: MissingConfiguration: no configuration at ~/config/lh/config.yaml: \"lh config default\" prints one to start from\n"
        );
    }
}

#[test]
fn one_record_reports_every_unknown_field_with_its_position() {
    let root = config("profiles:\n  a:\n    first: true\n    second: true\n");
    let shown = run(root.path(), &["config", "show", "--config", "config.yaml"]);
    assert_eq!(shown.status.code(), Some(1));
    assert_eq!(text(&shown), "");
    assert_eq!(
        error(&shown),
        concat!(
            "lh: InvalidConfig: unknown field `first` at line 3, column 5; unknown field `second` at line 4, column 5; allowed fields: ",
            "model, description, effort, rules, compact, hidden, tool_descriptions, mcp, agents, policy, shells, meter, mounts, private_mounts, compact_reserve, compaction, max_running_agents, retry_budget_s\n",
            "  path: ~/config.yaml\n  line: 3, column 5\n"
        )
    );
    let checked = run(root.path(), &["config", "check", "--config", "config.yaml"]);
    assert_eq!(checked.status.code(), Some(1));
    assert_eq!(
        text(&checked),
        format!(
            "{}\nChecked 1 profile (1 listed): 1 error.\n",
            error(&shown)
        )
    );
    assert_eq!(error(&checked), "");
}

#[test]
fn included_errors_name_only_the_file_that_wrote_the_field() {
    let root = config("crew: {include: crew}\n");
    let model = "{id: m, provider: {endpoint: https://provider.invalid}}";
    let typed = concat!(
        "lh: InvalidConfig: unknown variant `lowest`, expected one of `default`, `none`, ",
        "`minimal`, `low`, `medium`, `high`, `xhigh`, `max`\n",
        "  path: ~/crew/config.yaml\n  in: field `effort`\n  line: 4, column 13\n"
    )
    .to_owned();
    let missing = format!(
        "lh: FileNotFound: {}\n  path: ~/crew/missing.md\n  in: field `rules` of ~/crew/config.yaml\n  line: 4, column 12\n",
        std::io::Error::from_raw_os_error(2)
    );
    for (field, expected) in [("effort: lowest", typed), ("rules: [missing.md]", missing)] {
        put(
            root.path(),
            "crew/config.yaml",
            &format!("profiles:\n  lead:\n    model: {model}\n    {field}\n"),
        );
        let shown = run(
            root.path(),
            &[
                "config",
                "show",
                "--config",
                "config.yaml",
                "--profile",
                "crew/lead",
            ],
        );
        assert_eq!(shown.status.code(), Some(1));
        assert_eq!(text(&shown), "");
        assert_eq!(error(&shown), expected);

        let checked = run(root.path(), &["config", "check", "--config", "config.yaml"]);
        assert_eq!(checked.status.code(), Some(1));
        assert_eq!(error(&checked), "");
        assert_eq!(
            text(&checked),
            format!("{expected}\nChecked 1 profile (1 listed): 1 error.\n")
        );
    }
}

#[test]
fn merge_only_bases_check_cleanly() {
    let root = config(
        "base: &base {model: {id: m, provider: {endpoint: https://provider.invalid}}, effort: low}\nprofiles:\n  a: {<<: *base}\n  b: {<<: *base, effort: high}\n",
    );
    let checked = run(root.path(), &["config", "check", "--config", "config.yaml"]);
    assert_eq!(checked.status.code(), Some(0));
    assert_eq!(error(&checked), "");
    assert_eq!(text(&checked), "Checked 2 profiles (2 listed): 0 errors.\n");
}

#[test]
fn config_help_is_quiet_when_its_reader_closes_after_the_first_line() {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    use std::{io::Read, os::fd::OwnedFd, process::Stdio};

    let _forking = super::FORKING
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = tempdir();
    // On Linux the help fits in a pipe's default capacity, so the writer
    // could finish before the reader closes. A small pipe makes the close
    // happen while the help is still being written, as on a terminal.
    let (mut stdout, writer) = std::io::pipe().unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(
        // SAFETY: a live pipe descriptor; F_SETPIPE_SZ takes an integer size.
        unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETPIPE_SZ, 4096) },
        4096
    );
    let mut command = lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), root.path());
    command
        .args(["config", "help"])
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::piped());
    let mut child = lh_testkit::spawn(&mut command).unwrap();
    let first = lh_testkit::joined(std::thread::spawn(move || {
        let mut line = [0; b"# Configuring lh\n".len()];
        stdout.read_exact(&mut line).unwrap();
        line
    }));
    assert_eq!(&first, b"# Configuring lh\n");
    assert_eq!(lh_testkit::exited(&mut child), Some(1));
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .take(1024)
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(stderr, "");
}

#[test]
fn edit_opens_the_selected_source_even_when_it_is_invalid() {
    let root = tempdir();
    let file = root.path().join("work config.yaml");
    let editor = root.path().join("editor.sh");
    fs::write(&file, "not: [valid\n").unwrap();
    fs::write(
        &editor,
        "printf '%s\\n' 'default: a' 'profiles:' '  a:' '    model:' '      id: m' '      provider:' '        wire: chat_completions' '        endpoint: http://127.0.0.1:1' > \"$1\"\n",
    )
    .unwrap();

    let command = lh_testkit::lh(env!("CARGO_BIN_EXE_lh"), root.path());
    let mut command = command;
    command
        .env("VISUAL", "sh ./editor.sh")
        .env("EDITOR", "false")
        .args(["config", "edit", "--config", "work config.yaml"]);
    let edited = output(&mut command);
    assert!(edited.status.success(), "{edited:?}");
    assert!(fs::read_to_string(file).unwrap().contains("default: a"));
}

#[test]
fn config_path_names_the_effective_file_without_reading_or_creating_it() {
    let root = tempdir();
    let file = root.path().join("not-yet.yaml");
    let shown = run(root.path(), &["config", "path", "--config", "not-yet.yaml"]);

    assert!(shown.status.success(), "{shown:?}");
    assert_eq!(text(&shown), format!("{}\n", file.display()));
    assert!(!file.exists());
}

#[test]
fn check_rejects_untypable_key_aliases_and_accepts_valid_chord_overrides() {
    let valid = config(concat!(
        "models: {m: {id: m, provider: {endpoint: https://provider.invalid}}}\n",
        "profiles: {p: {model: models/m}}\n",
        "keys:\n",
        "  'alt+x s': stop\n",
        "  'alt+g g': timeline\n",
        "  'alt+space': help\n",
        "  'alt+S': sessions\n",
        // The example the manual prints, which a person writes as it says.
        "  'alt+c': compact\n",
        "  'ctrl+m': model\n",
    ));
    let ok = run(
        valid.path(),
        &["config", "check", "--config", "config.yaml"],
    );
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok));

    // A sequence a file names no command for is unbound, which is no error.
    let unbound = config(concat!(
        "models: {m: {id: m, provider: {endpoint: https://provider.invalid}}}\n",
        "profiles: {p: {model: models/m}}\n",
        "keys: {'ctrl+s': '', 'alt+g t': ''}\n",
    ));
    let ok = run(
        unbound.path(),
        &["config", "check", "--config", "config.yaml"],
    );
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok));

    // A key the draft answers is no binding, and is refused by name: a
    // chord of its editor, and the named key it erases with.
    for chord in ["alt+f", "ctrl+k", "backspace", "left"] {
        let taken = config(&format!(
            "models: {{m: {{id: m, provider: {{endpoint: https://provider.invalid}}}}}}\nprofiles: {{p: {{model: models/m}}}}\nkeys: {{{chord:?}: stop}}\n"
        ));
        let checked = run(
            taken.path(),
            &["config", "check", "--config", "config.yaml"],
        );
        assert_eq!(checked.status.code(), Some(1), "{chord}");
        assert!(
            text(&checked).contains("HandledKey") && text(&checked).contains(chord),
            "{chord}: {}",
            text(&checked)
        );
    }

    for bad_key in ["ctrl+i", "ctrl+h"] {
        let invalid = config(&format!(
            "models: {{m: {{id: m, provider: {{endpoint: https://provider.invalid}}}}}}\nprofiles: {{p: {{model: models/m}}}}\nkeys: {{{bad_key:?}: stop}}\n"
        ));
        let checked = run(
            invalid.path(),
            &["config", "check", "--config", "config.yaml"],
        );
        assert_eq!(checked.status.code(), Some(1), "{bad_key}");
        assert!(
            text(&checked).contains("InvalidKey") && text(&checked).contains(bad_key),
            "{bad_key}: {}",
            text(&checked)
        );
    }
}

#[test]
fn check_aggregates_invalid_keys_alongside_other_root_errors_with_field_and_path() {
    let invalid = config(concat!(
        "models: {m: {id: m, provider: {endpoint: https://provider.invalid}}}\n",
        "profiles: {p: {model: models/m}}\n",
        "notify: not-a-bool\n",
        "keys: {'ctrl+i': stop}\n",
    ));
    let checked = run(
        invalid.path(),
        &["config", "check", "--config", "config.yaml"],
    );
    assert_eq!(checked.status.code(), Some(1));
    let out = text(&checked);
    assert!(out.contains("notify"), "{out}");
    assert!(
        out.contains("InvalidKey")
            && out.contains("ctrl+i")
            && out.contains("in: field `keys` of ~/config.yaml"),
        "{out}"
    );
    assert!(out.contains("2 errors."), "{out}");
}
