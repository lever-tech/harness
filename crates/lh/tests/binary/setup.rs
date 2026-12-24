use crate::command::{Command, output};
use crate::lh;
use lh_testkit::{Peer, write};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const KEY: &str = "sk-or-synthetic-secret";

fn configure(dir: &Path, file: Value) {
    write(&dir.join("config.yaml"), file);
}
fn run(dir: &Path) -> Command {
    let mut command = lh(dir);
    command.args(["run", "--config", "config.yaml", "--session", "./session"]);
    command
}
fn finished() -> Vec<Vec<u8>> {
    vec![lh_testkit::response(&lh_testkit::chat(None))]
}
fn sent(peer: Peer) -> Value {
    serde_json::from_slice(&peer.finish()[0].body).unwrap()
}

#[test]
fn the_printed_default_is_a_configuration_once_it_is_a_file() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path().join("config/lh");
    let config = dir.join("config.yaml");

    // With none, the error says where one comes from, and nothing is written.
    let missing = output(lh(tmp.path()).args(["config", "show"]));
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.ends_with("\"lh config default\" prints one to start from\n"),
        "{stderr}"
    );
    assert!(!dir.exists());

    let printed = output(lh(tmp.path()).args(["config", "default"]));
    lh_testkit::succeeded(&printed);
    fs::create_dir_all(&dir).unwrap();
    fs::write(&config, &printed.stdout).unwrap();

    // An `agent` call is checked as the child's profile, which the default allows.
    for (call, code, described, decision) in [
        ("shell pwd", 4, "no shell rule matches: ask\n", "ask"),
        (
            "agent cheap",
            0,
            "agent rule for every call: allow\n",
            "allow",
        ),
    ] {
        let mut check = lh(tmp.path());
        check
            .args("policy check --config config/lh/config.yaml".split(' '))
            .args(call.split(' '));
        let policy = output(&mut check);
        assert_eq!(policy.status.code(), Some(code));
        assert_eq!(String::from_utf8_lossy(&policy.stdout), described);

        let mut check_json = lh(tmp.path());
        check_json
            .args("policy check --config config/lh/config.yaml --json".split(' '))
            .args(call.split(' '));
        let policy = output(&mut check_json);
        assert_eq!(policy.status.code(), Some(code));
        let stdout = String::from_utf8_lossy(&policy.stdout);
        assert!(
            stdout.contains(&format!(r#""decision":"{decision}""#)),
            "{stdout}"
        );
    }
    let show = output(lh(tmp.path()).args(["config", "show", "--profile", "openrouter"]));
    lh_testkit::succeeded(&show);
    let shown = String::from_utf8_lossy(&show.stdout);
    assert!(
        shown.starts_with("# profile openrouter of ~/config/lh/config.yaml\n"),
        "{shown}"
    );
    assert!(
        shown.contains("id: \"anthropic/claude-opus-5.5\"  # config.yaml:"),
        "{shown}"
    );
    assert!(
        shown.contains(r#"policy: {"agent": "allow"}  # default"#),
        "{shown}"
    );
}

#[test]
fn auth_finds_its_login_and_config_without_paths() {
    let tmp = lh_testkit::tempdir();
    // A saved login where `auth login` puts it without `--auth-dir`.
    let dir = tmp.path().join("state/lh/chatgpt");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    // Never expires, so `auth token` never refreshes: a refresh is a network call.
    let login = json!({"version":1,"state":"ready","access_token":"synthetic-access",
        "refresh_token":"synthetic-refresh","account_id":"fixture","expires_at":u64::MAX});
    for (name, bytes) in [
        ("lock", Vec::new()),
        ("credentials.json", login.to_string().into()),
    ] {
        fs::write(dir.join(name), bytes).unwrap();
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o600)).unwrap();
    }
    // No config yet: a token still needs no CA or proxy. With no HOME or XDG
    // variables at all, `--auth-dir` alone is enough.
    let token = output(lh(tmp.path()).args(["auth", "token"]));
    lh_testkit::succeeded(&token);
    assert_eq!(token.stdout, b"synthetic-access\n");
    let token = output(
        lh(tmp.path())
            .env_clear()
            .args(["auth", "token", "--auth-dir"])
            .arg(&dir),
    );
    lh_testkit::succeeded(&token);
    assert_eq!(token.stdout, b"synthetic-access\n");
    // The default config's CA applies without `--config`: one that is not a
    // certificate stops the login before any request. The login directory is
    // a regular file, so a client that did start would stop at creating it,
    // before the device request.
    let config = tmp.path().join("config/lh");
    fs::create_dir_all(&config).unwrap();
    let mut profile = lh_testkit::profile("fixture", "https://provider.invalid/x");
    profile["model"]["provider"]["ca_file"] = json!("ca.pem");
    write(&config.join("config.yaml"), lh_testkit::single(profile));
    fs::write(config.join("ca.pem"), "not a certificate").unwrap();
    let ca = config.join("ca.pem");
    let login = output(
        lh(tmp.path())
            .args(["auth", "login", "--auth-dir"])
            .arg(&ca),
    );
    assert_eq!(login.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&login.stderr).contains("InvalidCertificate"));
}

#[test]
fn run_sends_the_key_the_command_prints_and_merges_extra_body() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let extra = json!({"provider":{"only":["inference-net"],"allow_fallbacks":false},"metadata":{"trace":"t"}});
    let mut profile = lh_testkit::profile("test-model", &peer.url);
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] = json!("printenv SYNTHETIC_KEY");
    profile["model"]["extra_body"] = extra;
    configure(tmp.path(), lh_testkit::single(profile));
    let mut command = run(tmp.path());
    command
        .args(["--prompt", "Say finished.", "--json"])
        .env("SYNTHETIC_KEY", KEY);
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(0));
    let captured = peer.finish();
    let head = &captured[0].head;
    assert!(
        head.contains(&format!("authorization: Bearer {KEY}")),
        "{head}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"outcome\":\"completed\""), "{stdout}");
    assert!(!stdout.contains(KEY), "{stdout}");
    let sent: Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["provider"]["only"][0], "inference-net");
    assert_eq!(sent["provider"]["allow_fallbacks"], false);
    assert_eq!(sent["metadata"]["trace"], "t");
}

/// `lh auth token` exits 5 when only a new login helps, and a turn says to
/// log in; another key command's failure, exit 5 too, is its own. Either
/// fails after session creation but before the network, naming the profile and the
/// field, never the command, which may hold a key.
#[test]
fn only_the_login_key_command_asks_for_a_new_login() {
    let tmp = lh_testkit::tempdir();
    let missing = tmp.path().join("no-login");
    let token = output(
        lh(tmp.path())
            .args(["auth", "token", "--auth-dir"])
            .arg(&missing),
    );
    assert_eq!(token.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&token.stderr).contains("LoginRequired"));
    let login = format!(
        "{} auth token --auth-dir {}",
        env!("CARGO_BIN_EXE_lh"),
        missing.display()
    );
    for (command, error, hint) in [
        (login.as_str(), "LoginRequired", true),
        ("exit 5", "ApiKeyCommandFailed", false),
        ("exit 1", "ApiKeyCommandFailed", false),
    ] {
        let tmp = lh_testkit::tempdir();
        let mut profile = lh_testkit::profile("test-model", "http://127.0.0.1:9/chat/completions");
        profile["model"]["provider"]["allow_http"] = json!(true);
        profile["model"]["provider"]["api_key_command"] = json!(command);
        configure(tmp.path(), lh_testkit::single(profile));
        let output = output(run(tmp.path()).args(["--prompt", "Hello."]));
        assert_eq!(output.status.code(), Some(1), "{command}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(stderr.contains("lh auth login"), hint, "{stderr}");
        assert!(stderr.contains("field `api_key_command`"), "{stderr}");
        assert!(
            stderr.contains("profile") && stderr.contains("fixture"),
            "{stderr}"
        );
        let session = crate::command::session(tmp.path());
        assert!(session.exists());
        let log = lh_testkit::records(&session.join("log.jsonl"));
        assert!(
            log.iter()
                .any(|record| record["type"] == "done" && record["failure"]["error"] == error),
            "{log:?}"
        );
    }
}

#[test]
fn profile_selection_is_explicit_and_unknown_profiles_fail() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let mut first = lh_testkit::profile("model-first", &peer.url);
    first["model"]["provider"]["allow_http"] = json!(true);
    let mut second = lh_testkit::profile("model-second", &peer.url);
    second["model"]["provider"]["allow_http"] = json!(true);
    configure(
        tmp.path(),
        json!({"default":"first","profiles":{"first":first,"second":second}}),
    );
    let second = output(run(tmp.path()).args(["--profile", "second", "--prompt", "Say finished."]));
    lh_testkit::succeeded(&second);
    assert_eq!(sent(peer)["model"], "model-second");

    let missing = output(
        crate::lh(tmp.path())
            .args(["run", "--config", "config.yaml", "--state-dir"])
            .arg(tmp.path().join("daemon"))
            .args([
                "--session",
                "new",
                "--profile",
                "absent",
                "--prompt",
                "Hello.",
            ]),
    );
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("UnknownProfile"), "{stderr}");
}

#[test]
fn explicit_mismatched_config_fails_with_config_mismatch_across_commands() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let mut p = lh_testkit::profile("model-a", &peer.url);
    p["model"]["provider"]["allow_http"] = json!(true);
    configure(tmp.path(), lh_testkit::single(p.clone()));
    let other = tmp.path().join("other.yaml");
    std::fs::write(
        &other,
        serde_json::to_string(&lh_testkit::single(p)).unwrap(),
    )
    .unwrap();

    // Start the daemon with config.yaml via a normal run.
    let first = output(run(tmp.path()).args(["--prompt", "Hello."]));
    lh_testkit::succeeded(&first);
    let _ = peer.stop();

    let state = tmp.path().join("daemon");
    for args in [
        vec!["run", "--session", "new", "--prompt", "Hi"],
        vec!["sessions"],
        vec!["serve"],
        vec!["pipe"],
    ] {
        let mut cmd = crate::lh(tmp.path());
        cmd.args(&args)
            .arg("--config")
            .arg(&other)
            .arg("--state-dir")
            .arg(&state);
        let out = output(&mut cmd);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ConfigMismatch"), "{args:?}: {stderr}");
    }
}

#[test]
fn run_session_new_deletes_created_session_and_hides_id_when_settle_fails() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let mut p = lh_testkit::profile("model-a", &peer.url);
    p["model"]["provider"]["allow_http"] = json!(true);
    p["model"]["efforts"] = json!(["low"]);
    configure(tmp.path(), lh_testkit::single(p));

    // No `--state-dir`: the daemon this run needs is the test's own, started
    // where it would be, and ended with the test.
    let state = tmp.path().join("daemon");
    let out = output(
        crate::lh(tmp.path())
            .args(["run", "--config", "config.yaml"])
            .args(["--session", "new", "--effort", "max", "--prompt", "Hello."]),
    );
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("session "),
        "leaked session id on stderr: {stderr}"
    );

    let sessions_dir = state.join("sessions");
    let remaining: Vec<_> = std::fs::read_dir(&sessions_dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .collect();
    assert!(
        remaining.is_empty(),
        "settle failure leaked created session on disk: {remaining:?}"
    );
    let _ = peer.stop();
}

/// The variable a key command prints is named when it is not set, by the
/// check before anything runs and by the turn that needed it.
#[test]
fn a_key_that_is_not_set_is_named_by_the_check_and_by_the_turn() {
    let tmp = lh_testkit::tempdir();
    let mut profile = lh_testkit::profile("test-model", "http://127.0.0.1:9/chat/completions");
    profile["model"]["provider"]["allow_http"] = json!(true);
    profile["model"]["provider"]["api_key_command"] = json!("printenv LH_TEST_ABSENT");
    configure(tmp.path(), lh_testkit::single(profile));

    let checked = output(lh(tmp.path()).env_remove("LH_TEST_ABSENT").args([
        "config",
        "check",
        "--config",
        "config.yaml",
    ]));
    assert_eq!(checked.status.code(), Some(0), "{checked:?}");
    let said = String::from_utf8_lossy(&checked.stdout);
    assert!(
        said.ends_with("fixture cannot answer yet: LH_TEST_ABSENT is not set\n"),
        "{said}"
    );

    let mut turn = run(tmp.path());
    turn.env_remove("LH_TEST_ABSENT")
        .args(["--prompt", "Hello."]);
    let turn = output(&mut turn);
    assert_eq!(turn.status.code(), Some(1));
    let said = String::from_utf8_lossy(&turn.stderr);
    assert!(
        said.contains("LH_TEST_ABSENT is not set where the daemon started"),
        "{said}"
    );
    assert!(said.contains("fix"), "{said}");
}

/// Every example of the manual that begins at the root of a file is one `lh`
/// takes: what it copies from there, a person never has refused. An example
/// may name records it leaves to the reader, which stand in here.
#[test]
fn every_example_of_the_manual_is_a_configuration() {
    const MODEL: &str = "{id: m, provider: {endpoint: 'https://provider.invalid/x'}}";
    let stand_ins = [
        (
            "providers",
            "openai",
            "{endpoint: 'https://provider.invalid/x'}",
        ),
        ("models", "small", MODEL),
        ("servers", "files", "{command: [cat]}"),
        ("profiles", "stand-in", "{model: models/small}"),
    ];

    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    for mount in ["skills", "prompts"] {
        fs::create_dir_all(dir.join(mount)).unwrap();
    }

    let manual = output(lh(dir).args(["config", "help"]));
    lh_testkit::succeeded(&manual);
    let manual = String::from_utf8(manual.stdout).unwrap();
    let mut examples = 0;
    let mut failed = Vec::new();

    for part in manual.split("```yaml\n").skip(1) {
        let (example, _) = part.split_once("```").unwrap();

        // An indented one is a piece of the example before it.
        if example.starts_with(' ') {
            continue;
        }

        examples += 1;

        let mut text = example.to_owned();
        for (root, name, record) in stand_ins {
            let line = format!("  {name}: {record}\n");
            let head = format!("{root}:\n");

            if text.contains(&format!("  {name}: ")) {
                continue;
            }

            text = match text.contains(&head) {
                true => text.replacen(&head, &(head.clone() + &line), 1),
                false => text + &head + &line,
            };
        }

        if !text.contains("default: ") {
            text += "default: {profile: stand-in, model: models/small}\n";
        }

        fs::write(dir.join("config.yaml"), &text).unwrap();

        let checked = output(lh(dir).args(["config", "check", "--config", "config.yaml"]));
        if !checked.status.success() {
            let told = String::from_utf8_lossy(&checked.stderr);

            failed.push(format!("{text}\n{told}"));
        }
    }

    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(examples >= 15, "{examples}");
}
