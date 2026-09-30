mod support;
use serde_json::json;
use std::{
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
};
use support::{Peer, output};

const KEY: &str = "sk-or-synthetic-secret";
const ENDPOINT: &str = "https://provider.invalid/v1/chat/completions";

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_harness"))
}

fn write(path: &Path, bytes: &[u8], mode: u32) {
    let mut file = fs::File::create(path).unwrap();
    file.write_all(bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn credential_store(state: &Path, keys: &serde_json::Value) {
    let dir = state.join("harness/credentials");
    private_dir(&dir);
    write(&dir.join("lock"), b"", 0o600);
    write(
        &dir.join("keys.json"),
        serde_json::to_vec(keys).unwrap().as_slice(),
        0o600,
    );
}

#[test]
fn auth_add_without_a_controlling_terminal_fails_before_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = command();
    command
        .args(["auth", "add", "provider", "--endpoint", ENDPOINT])
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_STATE_HOME", tmp.path().join("state"));
    // SAFETY: setsid has no arguments and no memory side effects; the child may
    // only call async-signal-safe functions between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("TerminalRequired"), "{stderr}");
    assert!(!tmp.path().join("state/harness/credentials").exists());
}

#[test]
fn config_init_rejects_malformed_extra_body() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    write(&input, b"", 0o600);
    let mut command = command();
    command
        .args([
            "config",
            "init",
            "--profile",
            "test-profile",
            "--endpoint",
            "https://127.0.0.1:1/v1/chat/completions",
            "--model",
            "test-model",
            "--extra-body",
            "not json",
        ])
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .stdin(Stdio::from(fs::File::open(&input).unwrap()));
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("InvalidInvocation"), "{stderr}");
    assert!(!tmp.path().join("config/harness/config.json").exists());
}

#[test]
fn config_init_publishes_without_a_terminal_and_keeps_the_key_out() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let endpoint = "http://127.0.0.1:1/v1/chat/completions";
    credential_store(
        &state,
        &json!({"version":2,"providers":{"provider":{"key":KEY,"endpoint":endpoint}}}),
    );
    let input = tmp.path().join("input");
    write(&input, b"\n\nyes\n", 0o600);
    let mut command = command();
    command
        .args([
            "config",
            "init",
            "--profile",
            "test-profile",
            "--credential",
            "provider",
            "--model",
            "test-model",
            "--extra-body",
            "{\"provider\":{\"only\":[\"inference-net\"]}}",
        ])
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_STATE_HOME", &state)
        .stdin(Stdio::from(fs::File::open(&input).unwrap()));
    let output = output(&mut command);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written = fs::read_to_string(tmp.path().join("config/harness/config.json")).unwrap();
    assert!(!written.contains(KEY), "{written}");
    let config: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(config["default"], "test-profile");
    assert_eq!(config["profiles"]["test-profile"]["credential"], "provider");
    assert_eq!(config["profiles"]["test-profile"]["endpoint"], endpoint);
    assert_eq!(config["profiles"]["test-profile"]["model"], "test-model");
    assert_eq!(config["allow_http"], true);
    assert_eq!(
        config["profiles"]["test-profile"]["extra_body"]["provider"]["only"][0],
        "inference-net"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(KEY));
}

#[test]
fn config_init_with_missing_credential_fails_before_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    write(&input, b"", 0o600);
    let mut command = command();
    command
        .args([
            "config",
            "init",
            "--profile",
            "test-profile",
            "--credential",
            "ghost",
            "--model",
            "test-model",
        ])
        .env("XDG_CONFIG_HOME", tmp.path().join("config"))
        .env("XDG_STATE_HOME", tmp.path().join("state"))
        .stdin(Stdio::from(fs::File::open(&input).unwrap()));
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MissingCredential"), "{stderr}");
    assert!(!tmp.path().join("config/harness/config.json").exists());
}

#[test]
fn run_resolves_the_stored_credential_for_inference() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]})
    );
    let peer = Peer::start(vec![support::response(&body)]);
    credential_store(
        &state,
        &json!({"version":2,"providers":{"openrouter":{"key":KEY,"endpoint":peer.url}}}),
    );
    let config = tmp.path().join("config.json");
    let session = tmp.path().join("session");
    write(
        &config,
        serde_json::to_vec(&json!({
            "profiles":{"fixture":{
                "endpoint":peer.url,
                "model":"test-model",
                "credential":"openrouter"
            }},
            "allow_http":true,
            "policy":"policy.json",
            "cwd":"."
        }))
        .unwrap()
        .as_slice(),
        0o600,
    );
    write(
        &tmp.path().join("policy.json"),
        br#"{"version":1,"fallback":"deny","fragments":[]}"#,
        0o600,
    );
    let mut command = command();
    command
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--prompt",
            "Say finished.",
            "--json",
        ])
        .env("XDG_STATE_HOME", &state)
        .env("XDG_CONFIG_HOME", tmp.path().join("config"));
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(0));
    let captured = peer.finish();
    assert!(
        captured[0]
            .head
            .contains(&format!("authorization: Bearer {KEY}")),
        "{}",
        captured[0].head
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"outcome\":\"completed\""), "{stdout}");
    assert!(!stdout.contains(KEY), "{stdout}");
}

#[test]
fn run_merges_extra_body_into_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]})
    );
    let peer = Peer::start(vec![support::response(&body)]);
    let config = tmp.path().join("config.json");
    let session = tmp.path().join("session");
    write(
        &config,
        serde_json::to_vec(&json!({
            "profiles":{"fixture":{
                "endpoint":peer.url,
                "model":"test-model",
                "extra_body":{
                    "provider":{"only":["inference-net"],"allow_fallbacks":false},
                    "metadata":{"trace":"t"}
                }
            }},
            "allow_http":true,
            "policy":"policy.json",
            "cwd":"."
        }))
        .unwrap()
        .as_slice(),
        0o600,
    );
    write(
        &tmp.path().join("policy.json"),
        br#"{"version":1,"fallback":"deny","fragments":[]}"#,
        0o600,
    );
    let mut command = command();
    command
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--prompt",
            "Say finished.",
            "--json",
        ])
        .env("XDG_STATE_HOME", tmp.path().join("state"));
    let output = output(&mut command);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let captured = peer.finish();
    let sent: serde_json::Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["provider"]["only"][0], "inference-net");
    assert_eq!(sent["provider"]["allow_fallbacks"], false);
    assert_eq!(sent["metadata"]["trace"], "t");
}

#[test]
fn run_without_a_stored_credential_fails_without_contacting_the_network() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    credential_store(&state, &json!({"version":2,"providers":{}}));
    let config = tmp.path().join("config.json");
    let session = tmp.path().join("session");
    write(
        &config,
        serde_json::to_vec(&json!({
            "profiles":{"fixture":{
                "endpoint":"http://127.0.0.1:9/chat/completions",
                "model":"test-model",
                "credential":"openrouter"
            }},
            "allow_http":true,
            "policy":"policy.json",
            "cwd":"."
        }))
        .unwrap()
        .as_slice(),
        0o600,
    );
    write(
        &tmp.path().join("policy.json"),
        br#"{"version":1,"fallback":"deny","fragments":[]}"#,
        0o600,
    );
    let mut command = command();
    command
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--prompt",
            "Hello.",
        ])
        .env("XDG_STATE_HOME", &state);
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("MissingCredential"), "{stderr}");
}

#[test]
fn run_refuses_a_stored_credential_for_another_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    credential_store(
        &state,
        &json!({"version":2,"providers":{"provider":{"key":KEY,"endpoint":"http://127.0.0.1:1/v1/chat/completions"}}}),
    );
    let config = tmp.path().join("config.json");
    let session = tmp.path().join("session");
    write(
        &config,
        serde_json::to_vec(&json!({
            "profiles":{"fixture":{
                "endpoint":"http://127.0.0.1:9/chat/completions",
                "model":"test-model",
                "credential":"provider"
            }},
            "allow_http":true,
            "policy":"policy.json",
            "cwd":"."
        }))
        .unwrap()
        .as_slice(),
        0o600,
    );
    write(
        &tmp.path().join("policy.json"),
        br#"{"version":1,"fallback":"deny","fragments":[]}"#,
        0o600,
    );
    let mut command = command();
    command
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--prompt",
            "Hello.",
        ])
        .env("XDG_STATE_HOME", &state);
    let output = output(&mut command);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("CredentialEndpointMismatch"), "{stderr}");
}

#[test]
fn profile_selection_is_explicit_and_unknown_profiles_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let body = format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]})
    );
    let peer = Peer::start(vec![support::response(&body)]);
    let config = tmp.path().join("config.json");
    let session = tmp.path().join("session");
    write(
        &config,
        serde_json::to_vec(&json!({
            "default":"first",
            "profiles":{
                "first":{"endpoint":peer.url,"model":"model-first"},
                "second":{"endpoint":peer.url,"model":"model-second"}
            },
            "allow_http":true,
            "policy":"policy.json",
            "cwd":"."
        }))
        .unwrap()
        .as_slice(),
        0o600,
    );
    write(
        &tmp.path().join("policy.json"),
        br#"{"version":1,"fallback":"deny","fragments":[]}"#,
        0o600,
    );
    let mut run_command = command();
    run_command
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
            "--profile",
            "second",
            "--prompt",
            "Say finished.",
            "--json",
        ])
        .env("XDG_STATE_HOME", tmp.path().join("state"));
    let run_output = output(&mut run_command);
    assert_eq!(
        run_output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run_output.stderr)
    );
    let captured = peer.finish();
    let sent: serde_json::Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(sent["model"], "model-second");

    let mut missing = command();
    missing
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--session",
            tmp.path().join("other").to_str().unwrap(),
            "--profile",
            "absent",
            "--prompt",
            "Hello.",
        ])
        .env("XDG_STATE_HOME", tmp.path().join("state"));
    let missing_output = output(&mut missing);
    assert_eq!(missing_output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing_output.stderr);
    assert!(stderr.contains("UnknownProfile"), "{stderr}");
}
