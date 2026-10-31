use crate::lh;
use lh_testkit::{Peer, output, write};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const KEY: &str = "sk-or-synthetic-secret";

/// `dir/config.yaml` with the fields of `file`; every command asks.
fn configure(dir: &Path, file: Value) {
    let mut config = json!({"allow_http":true});
    config
        .as_object_mut()
        .unwrap()
        .extend(file.as_object().unwrap().clone());
    write(&dir.join("config.yaml"), config);
}
/// `lh run` in `dir` with its configuration and `dir/session`.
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
fn init_writes_the_default_starter_and_keeps_what_it_replaces() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path().join("config/lh");
    let config = dir.join("config.yaml");
    let init = |force: bool| {
        let mut command = lh(tmp.path());
        command.arg("init");
        if force {
            command.arg("--force");
        }
        output(&mut command)
    };
    let first = init(false);
    lh_testkit::succeeded(&first);
    let stdout = String::from_utf8_lossy(&first.stdout);
    let next = "profile claude is the default; it reads its key with: printenv ANTHROPIC_API_KEY";
    assert!(stdout.contains(next), "{stdout}");
    let written = fs::read(&config).unwrap();
    let mode = fs::metadata(&config).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // The config alone, as the prompts are built in: its one rule allows
    // agent calls, and shell and mcp calls ask.
    let names: Vec<_> = (fs::read_dir(&dir).unwrap())
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["config.yaml"]);
    assert_eq!(stdout.matches("Wrote ").count(), 1, "{stdout}");
    let policy = output(lh(tmp.path()).args([
        "policy",
        "check",
        "--config",
        "config/lh/config.yaml",
        "shell",
        "pwd",
    ]));
    assert_eq!(policy.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&policy.stdout).contains(r#""decision":"ask""#));
    // An `agent` call is checked as the child's profile, which the default allows.
    let agent = output(lh(tmp.path()).args([
        "policy",
        "check",
        "--config",
        "config/lh/config.yaml",
        "agent",
        "cheap",
    ]));
    assert_eq!(agent.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&agent.stdout).contains(r#""decision":"allow""#));
    // Each field, and where it comes from.
    let show = output(lh(tmp.path()).args(["config", "show", "--profile", "openrouter"]));
    lh_testkit::succeeded(&show);
    let shown = String::from_utf8_lossy(&show.stdout);
    assert!(shown.starts_with("# profile \"openrouter\" of "), "{shown}");
    for row in [
        r#"    model: "anthropic/claude-opus-5.5"  # profile"#,
        r#"    policy: {"agent": "allow"}  # file"#,
    ] {
        assert!(shown.contains(&format!("\n{row}\n")), "{shown}");
    }

    // Again, nothing changes; a changed file stays unless forced.
    let again = init(false);
    lh_testkit::succeeded(&again);
    assert!(String::from_utf8_lossy(&again.stdout).contains("is the default already"));
    fs::write(&config, "{}").unwrap();
    let second = init(false);
    assert_eq!(second.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&second.stderr).contains("PathAlreadyExists"));
    assert_eq!(fs::read(&config).unwrap(), b"{}");
    // Forced, the old file is kept beside it, once.
    lh_testkit::succeeded(&init(true));
    assert_eq!(fs::read(&config).unwrap(), written);
    assert_eq!(fs::read(dir.join("config.yaml.old")).unwrap(), b"{}");
    fs::write(&config, "{ }").unwrap();
    let kept = init(true);
    assert_eq!(kept.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&kept.stderr).contains("PathAlreadyExists"));
    assert_eq!(fs::read(dir.join("config.yaml.old")).unwrap(), b"{}");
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
    write(
        &config.join("config.yaml"),
        json!({"ca_file":"ca.pem","profiles":{}}),
    );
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
fn run_sends_the_key_the_command_prints() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let profile = json!({"endpoint":peer.url,"model":"test-model","api_key_command":"printenv SYNTHETIC_KEY"});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    let output = output(
        run(tmp.path())
            .args(["--prompt", "Say finished.", "--json"])
            .env("SYNTHETIC_KEY", KEY),
    );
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
}

#[test]
fn run_merges_extra_body_into_the_request() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    let extra = json!({
        "provider":{"only":["inference-net"],"allow_fallbacks":false},
        "metadata":{"trace":"t"}
    });
    let profile = json!({"endpoint":peer.url,"model":"test-model","extra_body":extra});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    lh_testkit::succeeded(&output(run(tmp.path()).args(["--prompt", "Say finished."])));
    let sent = sent(peer);
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["provider"]["only"][0], "inference-net");
    assert_eq!(sent["provider"]["allow_fallbacks"], false);
    assert_eq!(sent["metadata"]["trace"], "t");
}

#[test]
fn run_with_a_failing_key_command_fails_before_the_session_or_network() {
    let tmp = lh_testkit::tempdir();
    let profile = json!({"endpoint":"http://127.0.0.1:9/chat/completions","model":"test-model","api_key_command":"exit 1"});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    let output = output(run(tmp.path()).args(["--prompt", "Hello."]));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ApiKeyCommandFailed"), "{stderr}");
    // The profile and the field, never the command, which may hold a key.
    assert!(
        stderr.contains("profile") && stderr.contains("fixture"),
        "{stderr}"
    );
    assert!(stderr.contains("field `api_key_command`"), "{stderr}");
    assert!(!tmp.path().join("session").exists());
}

/// A key refused with 401 is fetched again; the same key is not sent again.
#[test]
fn the_same_key_after_a_401_fails_at_once() {
    let tmp = lh_testkit::tempdir();
    let refused = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let peer = Peer::start(vec![refused.to_vec()]);
    let profile =
        json!({"endpoint":peer.url,"model":"test-model","api_key_command":"printf synthetic-key"});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    let output = output(run(tmp.path()).args(["--prompt", "Hello."]));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("KeyRejected"), "{stderr}");
    assert!(!stderr.contains("lh auth login"), "{stderr}");
    assert!(!stderr.contains("synthetic-key"), "{stderr}");
    assert_eq!(peer.finish().len(), 1);
}

/// `lh auth token` exits 5 when only a new login helps, and a turn says to
/// log in; another key command's exit 5 is its own failure.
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
    ] {
        let profile = json!({"endpoint":"http://127.0.0.1:9/chat/completions","model":"test-model","api_key_command":command});
        configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
        let output = output(run(tmp.path()).args(["--prompt", "Hello."]));
        assert_eq!(output.status.code(), Some(1), "{command}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(stderr.contains("lh auth login"), hint, "{stderr}");
        assert!(stderr.contains("field `api_key_command`"), "{stderr}");
        assert!(!tmp.path().join("session").exists());
    }
}

#[test]
fn profile_selection_is_explicit_and_unknown_profiles_fail() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::start(finished());
    configure(
        tmp.path(),
        json!({"default":"first","profiles":{
            "first":{"endpoint":peer.url,"model":"model-first"},
            "second":{"endpoint":peer.url,"model":"model-second"}
        }}),
    );
    let second = output(run(tmp.path()).args(["--profile", "second", "--prompt", "Say finished."]));
    lh_testkit::succeeded(&second);
    assert_eq!(sent(peer)["model"], "model-second");

    let missing = output(run(tmp.path()).args(["--profile", "absent", "--prompt", "Hello."]));
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("UnknownProfile"), "{stderr}");
}
