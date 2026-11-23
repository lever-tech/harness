use crate::command::Command;
use crate::lh;
use lh_testkit::{
    Peer, assert_prefix_stable, body, call, chat, events, exited, records, response, stream, write,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

/// Further attempts per model call, which no config changes.
const RETRIES: usize = 1;
const WIRES: [&str; 3] = ["chat_completions", "openai_responses", "anthropic_messages"];

fn checkpoint(summary: &str) -> (String, String) {
    said(
        "assistant",
        &format!(
            "Checkpoint from earlier work. Continue the user's task using this summary and the verbatim messages that follow; do not summarize again. Outputs of earlier calls remain stored: `load` of `/` lists them.\n\n{summary}"
        ),
    )
}

fn turn<'a>(config: &'a str, session: &'a str, prompt: &'a str) -> [&'a str; 8] {
    let flags = ["run", "--config", config, "--session", session, "--prompt"];
    [
        flags[0], flags[1], flags[2], flags[3], flags[4], flags[5], prompt, "--json",
    ]
}
fn turned(dir: &Path, prompt: &str) -> Command {
    let mut command = lh(dir);
    command.args(turn("config", "./session", prompt));
    command
}
fn run(dir: &Path, prompt: &str) -> Output {
    crate::command::output(&mut turned(dir, prompt))
}
fn run_with(dir: &Path, prompt: &str, args: &[&str]) -> Output {
    crate::command::output(turned(dir, prompt).args(args))
}
fn read(dir: &Path, path: &str) -> Vec<u8> {
    if let Some(index) = path
        .strip_prefix("session/tool-")
        .and_then(|s| s.strip_suffix(".bin"))
    {
        let index: usize = index.parse().unwrap();
        let log = log(dir);
        let result = log
            .iter()
            .filter(|r| r["message"]["role"] == "tool")
            .nth(index)
            .expect("tool result")["message"]["result"]
            .clone();
        let id = result["value"]["id"]
            .as_str()
            .expect("primary output value");
        return fs::read(crate::command::session(dir).join("objects").join(id)).unwrap();
    }
    fs::read(crate::command::path(dir, path)).unwrap()
}
fn log_path(dir: &Path) -> PathBuf {
    crate::command::path(dir, "session/conversation.jsonl")
}
fn log(dir: &Path) -> Vec<Value> {
    records(&log_path(dir))
}
fn of_type<'a>(log: &'a [Value], kind: &str) -> Vec<&'a Value> {
    log.iter().filter(|r| r["type"] == kind).collect()
}
/// Each attempt's count of replies sent without their reasoning.
fn unsent(dir: &Path) -> Vec<u64> {
    let log = log(dir);
    let attempts = of_type(&log, "attempt").into_iter();
    attempts
        .map(|r| r["unsent_thinking"].as_u64().unwrap_or(0))
        .collect()
}
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}
fn config_of(dir: &Path) -> Value {
    serde_json::from_slice(&read(dir, "config")).unwrap()
}
/// Claude needs a reply limit, so fixtures that set none get one. Commands run
/// through the POSIX shell, so these tests run on a machine without bash: the
/// shipped default, bash, is one test's subject, not every fixture's.
fn configure(dir: &Path, mut profile: Value) {
    if profile.get("retry_budget_s").is_none() {
        profile["retry_budget_s"] = 1.into();
    }
    if profile["model"]["provider"]["wire"] == "anthropic_messages"
        && profile["model"].get("max_tokens").is_none()
    {
        profile["model"]["max_tokens"] = 1024.into();
    }
    profile
        .as_object_mut()
        .unwrap()
        .entry("shells")
        .or_insert_with(|| lh_testkit::default_shell(lh_testkit::sh()));
    write(&dir.join("config"), lh_testkit::single(profile));
}

fn configure_servers(dir: &Path, mut profile: Value, servers: Value) {
    if profile.get("retry_budget_s").is_none() {
        profile["retry_budget_s"] = 1.into();
    }
    profile
        .as_object_mut()
        .unwrap()
        .entry("shells")
        .or_insert_with(|| lh_testkit::default_shell(lh_testkit::sh()));
    write(
        &dir.join("config"),
        json!({
            "default": "fixture",
            "servers": servers,
            "profiles": {"fixture": profile},
        }),
    );
}

fn merge(target: &mut Value, patch: Value) {
    for (key, value) in patch.as_object().unwrap() {
        if value.is_null() {
            target.as_object_mut().unwrap().remove(key);
        } else if key == "model" || key == "provider" {
            merge(&mut target[key], value.clone());
        } else {
            target[key] = value.clone();
        }
    }
}
const COMPACT: &str = include_str!("../../../host/src/prompts/compact.md");
/// A policy that lets the fixtures' commands run: one `sh -c` script in quotes,
/// or a plain command whose arguments do not chain, redirect, or expand.
fn allow() -> Value {
    // Commands may load a stored output: a rule sees it as `< "NAME"`.
    let commands = r#"sh -c '[^']*'|(pwd|printf|true|echo|sleep|cat|exit)( [^;&|<>$`()
]*)?( < "\w+")?"#;
    json!({"shell": {(commands): "allow"}})
}
/// A shell call that sends its stdout as a file.
fn view(index: usize, id: &str, command: &str) -> Value {
    tool_call(index, id, "shell", json!({"command":command,"view":true}))
}
include!("agent/wires.rs");
include!("agent/calls.rs");
include!("agent/shell.rs");
include!("agent/cancellation.rs");
include!("agent/history.rs");
include!("agent/streams.rs");
include!("agent/records.rs");
include!("agent/reasoning.rs");
include!("agent/compaction.rs");
include!("agent/timing.rs");
include!("agent/children.rs");
include!("agent/mcp.rs");
