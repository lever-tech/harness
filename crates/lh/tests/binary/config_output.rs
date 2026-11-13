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
fn check_prints_separate_ordinary_errors_without_unused_warnings() {
    let root = config(
        "profiles:\n  first:\n    model: {}\n  second:\n    model: {id: m, provider: {}}\nunused: {}\n",
    );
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

#[test]
fn unused_warnings_are_shallow_and_a_reached_worker_is_a_record() {
    let root = config(
        "models:\n  pool: {live: {id: m, provider: {endpoint: https://provider.invalid}}, dead: {}}\n  idle: {}\nuntouched: {nested: {field: true}}\nworker: {model: models/pool/live}\nprofiles: {lead: {model: models/pool/live, agents: [worker]}}\n",
    );
    let checked = run(root.path(), &["config", "check", "--config", "config.yaml"]);
    assert_eq!(checked.status.code(), Some(0));
    assert_eq!(error(&checked), "");
    assert_eq!(
        text(&checked),
        "unused entry models/idle (~/config.yaml:3)\nunused entry untouched (~/config.yaml:4)\nChecked 2 profiles (1 listed): 0 errors, 2 warnings.\n"
    );
}

const DEFAULTS: &str = r#"shell: "printf '%s\\n' env -C \"$PWD\" bash -c"  # default
compact_reserve: 32000  # default
compaction: {"keep_user_tokens":0,"mask_outputs":false,"summary_model":null,"tail_tokens":20000}  # default
command_output_bytes: 32768  # default
command_timeout_s: 60  # default
max_running_agents: 4  # default
retry_budget_s: 300  # default
"#;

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
rules: ["~/crew/rules.md"]  # crew/config.yaml:3
agents: ["crew/worker"]  # crew/config.yaml:3
"#;
    assert_eq!(
        text(&shown),
        format!(
            "{expected}{DEFAULTS}# servers/slack: absent\npolicy: {{\"agent\": \"allow\"}}  # default\n"
        )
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
            "lh: MissingConfiguration: no configuration at ~/config/lh/config.yaml: run \"lh init\" to write a starter\n"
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
            "model, effort, rules, compact, tool_descriptions, mcp, agents, policy, shell, mounts, compact_threshold, compact_reserve, compaction, command_output_bytes, command_timeout_s, max_running_agents, retry_budget_s\n",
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
        "  path: ~/crew/config.yaml\n  line: 4, column 13\n"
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
