mod support;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use support::{Peer, harness, output, write};

const KEY: &str = "sk-or-synthetic-secret";

/// `dir/config.json` with the fields of `file`, and a deny-all
/// `dir/policy.json`.
fn configure(dir: &Path, file: Value) {
    let mut config = json!({"allow_http":true,"policy":"policy.json","cwd":"."});
    config
        .as_object_mut()
        .unwrap()
        .extend(file.as_object().unwrap().clone());
    write(&dir.join("config.json"), config);
    let policy = json!({"version":1,"fallback":"deny","fragments":[]});
    write(&dir.join("policy.json"), policy);
}
/// `harness run` in `dir` with its configuration and `dir/session`.
fn run(dir: &Path) -> Command {
    let mut command = harness(dir);
    command.args(["run", "--config", "config.json", "--session", "session"]);
    command
}
fn finished() -> Vec<Vec<u8>> {
    vec![support::response(&support::chat(None))]
}
fn sent(peer: Peer) -> Value {
    serde_json::from_slice(&peer.finish()[0].body).unwrap()
}

#[test]
fn init_writes_an_ask_only_starter_and_never_overwrites() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("config/harness");
    let init = || output(harness(tmp.path()).arg("init"));
    let first = init();
    support::succeeded(&first);
    assert!(String::from_utf8_lossy(&first.stdout).contains("api_key_command"));
    let written = fs::read(dir.join("config.json")).unwrap();
    for name in ["config.json", "policy.json"] {
        let mode = fs::metadata(dir.join(name)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
    let policy = output(harness(tmp.path()).args([
        "policy",
        "check",
        "--policy",
        "config/harness/policy.json",
        "--command",
        "pwd",
    ]));
    assert_eq!(policy.status.code(), Some(4));

    fs::remove_file(dir.join("policy.json")).unwrap();
    let second = init();
    assert_eq!(second.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&second.stderr).contains("PathAlreadyExists"));
    assert_eq!(fs::read(dir.join("config.json")).unwrap(), written);
    assert!(!dir.join("policy.json").exists());
}

#[test]
fn run_sends_the_key_the_command_prints() {
    let tmp = tempfile::tempdir().unwrap();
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
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(finished());
    let extra = json!({
        "provider":{"only":["inference-net"],"allow_fallbacks":false},
        "metadata":{"trace":"t"}
    });
    let profile = json!({"endpoint":peer.url,"model":"test-model","extra_body":extra});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    support::succeeded(&output(run(tmp.path()).args(["--prompt", "Say finished."])));
    let sent = sent(peer);
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["provider"]["only"][0], "inference-net");
    assert_eq!(sent["provider"]["allow_fallbacks"], false);
    assert_eq!(sent["metadata"]["trace"], "t");
}

#[test]
fn run_with_a_failing_key_command_fails_before_the_session_or_network() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = json!({"endpoint":"http://127.0.0.1:9/chat/completions","model":"test-model","api_key_command":"exit 1"});
    configure(tmp.path(), json!({"profiles":{"fixture":profile}}));
    let output = output(run(tmp.path()).args(["--prompt", "Hello."]));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ApiKeyCommandFailed"), "{stderr}");
    assert!(!tmp.path().join("session").exists());
}

#[test]
fn profile_selection_is_explicit_and_unknown_profiles_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let peer = Peer::start(finished());
    configure(
        tmp.path(),
        json!({"default":"first","profiles":{
            "first":{"endpoint":peer.url,"model":"model-first"},
            "second":{"endpoint":peer.url,"model":"model-second"}
        }}),
    );
    let second = output(run(tmp.path()).args(["--profile", "second", "--prompt", "Say finished."]));
    support::succeeded(&second);
    assert_eq!(sent(peer)["model"], "model-second");

    let missing = output(run(tmp.path()).args(["--profile", "absent", "--prompt", "Hello."]));
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("UnknownProfile"), "{stderr}");
}
