//! One-shot controls exercise the real CLI and the terminal's shared authority.
//! Reuses the sibling terminal tests' PTY and gated offline provider.
use crate::tui::{Pty, chat, configure, ready, session_path, shared};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Output, Stdio},
};

fn invoke(root: &Path, args: &[&str], input: Option<&Path>, views: &mut [&mut Pty]) -> Output {
    invoke_to(root, args, input, views, Stdio::piped())
}

/// Control replies are bounded single lines. Keep every terminal draining
/// until the caller exits, including while a provider reply is held open.
fn invoke_to(
    root: &Path,
    args: &[&str],
    input: Option<&Path>,
    views: &mut [&mut Pty],
    stdout: Stdio,
) -> Output {
    invoke_command(root, crate::lh(root), args, input, views, stdout)
}

fn invoke_without_config_home(root: &Path, args: &[&str], stdout: Stdio) -> Output {
    let mut command = crate::lh(root);
    command.env_remove("HOME").env_remove("XDG_CONFIG_HOME");
    invoke_command(root, command, args, None, &mut [], stdout)
}

fn invoke_command(
    root: &Path,
    mut command: std::process::Command,
    args: &[&str],
    input: Option<&Path>,
    views: &mut [&mut Pty],
    stdout: Stdio,
) -> Output {
    let stdin = input.map_or_else(Stdio::null, |path| File::open(path).unwrap().into());
    command
        .args(args)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", root);
    let mut child = command
        .stdin(stdin)
        .stdout(stdout)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let exited = lh_testkit::until(|| {
        for view in views.iter_mut() {
            view.read();
        }
        child.try_wait().unwrap().is_some()
    });
    if !exited {
        let _ = child.kill();
    }
    let output = child.wait_with_output().unwrap();
    assert!(exited, "control caller hung: {args:?}: {output:?}");
    output
}

fn success(output: Output) -> Value {
    lh_testkit::succeeded(&output);
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(output.stdout.ends_with(b"\n"), "{output:?}");
    assert_eq!(output.stdout.iter().filter(|b| **b == b'\n').count(), 1);
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["version"], 1);
    // The response is one compact JSON line.
    assert_eq!(
        serde_json::to_vec(&value).unwrap().len() + 1,
        output.stdout.len()
    );
    value
}

fn rejected(output: Output, code: i32, name: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let named = String::from_utf8_lossy(&output.stderr).starts_with(&format!("lh: {name}"));
    assert!(named, "{output:?}");
}

/// The contents of the user messages among `messages`.
fn users<'a>(messages: impl IntoIterator<Item = &'a Value>) -> Vec<&'a Value> {
    let users = messages.into_iter().filter(|m| m["role"] == "user");
    users.map(|m| &m["content"]).collect()
}

/// The `done` records of a log.
fn dones(records: &[Value]) -> Vec<&Value> {
    records.iter().filter(|r| r["type"] == "done").collect()
}

/// How many records are of `kind`.
fn kinds(records: &[Value], kind: &str) -> usize {
    records.iter().filter(|r| r["type"] == kind).count()
}

fn status(root: &Path, session: &str, views: &mut [&mut Pty]) -> Value {
    success(invoke(root, &["status", "--session", session], None, views))
}

#[test]
fn busy_status_is_read_only_and_file_or_stdin_send_survives_its_caller() {
    for from_stdin in [false, true] {
        let tmp = lh_testkit::tempdir();
        let replies = [
            "initial control reply",
            "detached sender input consumed",
            "both detached sends consumed",
        ];
        let provider =
            shared::Provider::start(replies.iter().map(|text| chat(None, text)).collect());
        configure(tmp.path(), &provider.url());
        let mut terminal = Pty::start(tmp.path(), &["--name", "unchanged control name"]);
        terminal.until(&ready());
        terminal.send(b"initial control prompt\r");
        provider.arrived(0, &mut [&mut terminal]);
        terminal.until_running();
        let session = session_path(tmp.path());
        let log = session.join("conversation.jsonl");
        let before = fs::read(&log).unwrap();
        let at = session.to_str().unwrap();
        let observed = status(tmp.path(), at, &mut [&mut terminal]);
        assert!(observed["busy"].as_u64().unwrap() > 0);
        assert!(observed["seen"].is_null() || observed["seen"].as_u64().is_some());
        let target = observed["target"].as_str().unwrap();
        assert!(!target.is_empty());
        assert_eq!(
            observed,
            json!({"version":1,"type":"status","busy":observed["busy"],
                "seen":observed["seen"],"log":{"bytes":before.len()},"queued":0,"questions":0,"target":target})
        );
        let id = session.file_name().unwrap().to_str().unwrap();
        assert_eq!(status(tmp.path(), id, &mut [&mut terminal]), observed);
        assert_eq!(fs::read(&log).unwrap(), before, "status mutated the log");

        let queued = "evidence from an exited sender\nsecond line stays exact";
        let prompt = tmp.path().join("evidence.txt");
        fs::write(&prompt, queued).unwrap();
        let file = if from_stdin {
            "-"
        } else {
            prompt.to_str().unwrap()
        };
        let args = [
            "send",
            "--config",
            "config/lh/config.yaml",
            "--target",
            target,
            "--prompt-file",
            file,
        ];
        let stdin = from_stdin.then_some(prompt.as_path());
        let accepted = success(invoke(tmp.path(), &args, stdin, &mut [&mut terminal]));
        let receipt = &accepted["receipt"];
        assert!(!receipt["client"].as_str().unwrap().is_empty());
        assert!(receipt["id"].as_u64().unwrap() > 0);
        assert_eq!(
            accepted,
            json!({"version":1,"type":"accepted","receipt":{
                "input":receipt["input"],"client":receipt["client"],"id":receipt["id"]},
                "run":observed["busy"],"queued":true})
        );
        let waiting = status(tmp.path(), at, &mut [&mut terminal]);
        let mut expected = observed.clone();
        expected["queued"] = json!(1);
        let admitted = fs::read(&log).unwrap();
        expected["seen"] = json!(admitted.len());
        expected["log"] = json!({"bytes":admitted.len()});
        assert_eq!(waiting["target"], observed["target"]);
        expected["target"] = waiting["target"].clone();
        assert_eq!(waiting, expected);
        assert!(admitted.starts_with(&before));
        let lines = admitted[before.len()..]
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty());
        let suffix: Vec<Value> = lines
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(suffix.len(), 1);
        // A hidden durable admission, not a transcript insertion.
        assert_eq!(suffix[0]["type"], "accepted");
        assert_eq!(suffix[0]["input"], receipt["input"]);

        // Reuse the original target after ordinary progress in the same run.
        provider.reply();
        provider.arrived(1, &mut [&mut terminal]);
        let progressed = status(tmp.path(), at, &mut [&mut terminal]);
        assert_eq!(progressed["busy"], observed["busy"]);
        assert!(progressed["seen"].as_u64().unwrap() > observed["seen"].as_u64().unwrap());
        let later_prompt = "ordinary send using the original busy target";
        let args = ["send", "--target", target, "--prompt", later_prompt];
        let later = success(invoke(tmp.path(), &args, None, &mut [&mut terminal]));
        let expected = json!(["accepted", observed["busy"], true]);
        assert_eq!(
            json!([later["type"], later["run"], later["queued"]]),
            expected
        );

        // Both senders and the last receiving view leave before work finishes.
        assert!(lh_testkit::runtime_socket(tmp.path()).is_some());
        terminal.quit();
        provider.reply();
        provider.arrived(2, &mut []);
        provider.reply();
        let released = lh_testkit::until(|| lh_testkit::runtime_socket(tmp.path()).is_none());
        assert!(
            released,
            "accepted work did not finish and release its runtime"
        );
        if !from_stdin {
            let completed = fs::read(&log).unwrap();
            let send = ["send", "--target", target, "--prompt", "must not restart"];
            for args in [&send[..], &["cancel", "--target", target]] {
                rejected(
                    invoke(tmp.path(), args, None, &mut []),
                    6,
                    "RuntimeIncarnation",
                );
            }
            assert_eq!(fs::read(&log).unwrap(), completed);
        }
        // Controls attach only; even ordinary configured status cannot restart
        // an authority after its accepted work and final view have gone.
        let offline = invoke(tmp.path(), &["status", "--session", at], None, &mut []);
        assert!(
            !offline.status.success(),
            "status unexpectedly started a runtime"
        );
        assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
        let records = lh_testkit::records(&log);
        let prompts = ["initial control prompt", queued, later_prompt];
        assert_eq!(users(records.iter().map(|r| &r["message"])), prompts);
        assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 1);
        let done = dones(&records);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["outcome"], "completed");
        let requests = provider.finish();
        assert_eq!(requests.len(), 3, "sender disconnect duplicated inference");
        let body = lh_testkit::body(&requests[2]);
        assert_eq!(users(body["messages"].as_array().unwrap()), prompts);
    }
}

#[test]
fn lost_receipt_output_preserves_one_orphan_for_a_real_receiving_view() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "cancelled work must not complete")]);
    configure(tmp.path(), &provider.url());
    let mut terminal = Pty::start(tmp.path(), &[]);
    terminal.until(&ready());
    terminal.send(b"root before lost receipt\r");
    provider.arrived(0, &mut [&mut terminal]);
    let session = session_path(tmp.path());
    let log = session.join("conversation.jsonl");
    let observed = status(tmp.path(), session.to_str().unwrap(), &mut [&mut terminal]);
    let target = observed["target"].as_str().unwrap();
    terminal.quit();

    let queued = "orphan evidence:  first line\nsecond line stays exact";
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    // The real receipt write fails, not admission or a simulated transport.
    let args = ["send", "--target", target, "--prompt", queued];
    let output = invoke_to(
        tmp.path(),
        &args,
        None,
        &mut [],
        Stdio::from(OwnedFd::from(writer)),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("outcome may be unknown; shared work may still run."),
        "{output:?}"
    );
    rejected(output, 1, "BrokenPipe");
    let waiting = status(tmp.path(), session.to_str().unwrap(), &mut []);
    let mut expected = observed.clone();
    expected["queued"] = json!(1);
    expected["seen"] = waiting["seen"].clone();
    expected["log"] = json!({"bytes":fs::metadata(&log).unwrap().len()});
    // Lost output neither retried nor cancelled the admission.
    assert_eq!(waiting, expected);
    let cancelled = success(invoke(
        tmp.path(),
        &["cancel", "--target", target],
        None,
        &mut [],
    ));
    let expected = json!({"version":1,"type":"cancel","run":observed["busy"],"requested":true});
    assert_eq!(cancelled, expected);
    provider.expect_closed();
    // Durable recovery does not pin an idle runtime.
    assert!(lh_testkit::until(
        || lh_testkit::runtime_socket(tmp.path()).is_none()
    ));

    let mut recovered = Pty::start(tmp.path(), &["--session", session.to_str().unwrap()]);
    recovered.until(queued);
    recovered.idle();
    let shown = recovered.shown();
    assert_eq!(shown.matches(queued).count(), 1, "{shown}");
    // Ctrl-U erases one line only; Ctrl-C clears the whole recovered draft,
    // so Ctrl-D (quit only with nothing typed) then exits.
    recovered.send(b"\x03");
    recovered.quit();
    assert!(lh_testkit::until(
        || lh_testkit::runtime_socket(tmp.path()).is_none()
    ));
    // The orphan returned rather than executed.
    let records = lh_testkit::records(&log);
    assert_eq!(
        users(records.iter().map(|r| &r["message"])),
        ["root before lost receipt"]
    );
    let done = dones(&records);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    // The lost receipt duplicated no inference.
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn stale_targets_refuse_live_successors_and_exact_cancel_spares_a_sibling() {
    let tmp = lh_testkit::tempdir();
    let replies = vec![
        chat(None, "first run completed"),
        chat(None, "cancelled successor must not complete"),
    ];
    let provider = shared::Provider::start(replies);
    let sibling_provider = shared::Provider::start(vec![chat(None, "sibling completed normally")]);
    configure(tmp.path(), &provider.url());
    let sibling_config = tmp.path().join("sibling.json");
    let (_, mut config) = crate::tui::config_file(tmp.path());
    config["profiles"]["fixture"]["endpoint"] = json!(sibling_provider.url());
    lh_testkit::write(&sibling_config, config);

    let mut terminal = Pty::start(tmp.path(), &[]);
    terminal.until(&ready());
    terminal.send(b"first control run\r");
    provider.arrived(0, &mut [&mut terminal]);
    let session = session_path(tmp.path());
    let at = session.to_str().unwrap();
    let old = status(tmp.path(), at, &mut [&mut terminal]);
    provider.reply();
    terminal.until("first run completed");
    terminal.idle();
    terminal.send(b"live successor run\r");
    provider.arrived(1, &mut [&mut terminal]);
    provider.stream_text(1, "the exact successor connection is live");
    terminal.until("the exact successor connection is live");

    let sibling_session = tmp.path().join("state/lh/sessions/control-sibling");
    let (sibling_at, config) = (
        sibling_session.to_str().unwrap(),
        sibling_config.to_str().unwrap(),
    );
    let mut sibling = Pty::start(tmp.path(), &["--config", config, "--session", sibling_at]);
    sibling.until(&ready());
    sibling.send(b"independent sibling work\r");
    sibling_provider.arrived(0, &mut [&mut terminal, &mut sibling]);
    let mut views = [&mut terminal, &mut sibling];
    let current = status(tmp.path(), at, &mut views);
    let other = status(tmp.path(), sibling_at, &mut views);
    assert_ne!(current["busy"], old["busy"]);
    assert_ne!(current["target"], other["target"]);
    let log = session.join("conversation.jsonl");
    let before = fs::read(&log).unwrap();
    let sibling_log = sibling_session.join("conversation.jsonl");
    let sibling_before = fs::read(&sibling_log).unwrap();
    let stale = old["target"].as_str().unwrap();
    let send = ["send", "--target", stale, "--prompt", "must never queue"];
    for args in [&send[..], &["cancel", "--target", stale]] {
        rejected(
            invoke(tmp.path(), args, None, &mut views),
            6,
            "RuntimeChanged",
        );
    }
    assert_eq!(status(tmp.path(), at, &mut views), current);
    assert_eq!(fs::read(&log).unwrap(), before);
    let cancel = ["cancel", "--target", current["target"].as_str().unwrap()];
    let cancelled = success(invoke(tmp.path(), &cancel, None, &mut views));
    let expected = json!({"version":1,"type":"cancel","run":current["busy"],"requested":true});
    assert_eq!(cancelled, expected);
    terminal.until("cancelled · ");
    terminal.idle();
    provider.expect_closed();
    assert_eq!(fs::read(&sibling_log).unwrap(), sibling_before);
    assert_eq!(status(tmp.path(), sibling_at, &mut [&mut sibling]), other);
    sibling_provider.reply();
    sibling.until("sibling completed normally");
    sibling.idle();
    terminal.quit();
    sibling.quit();
    let records = lh_testkit::records(&log);
    let done = dones(&records);
    assert_eq!(done.len(), 2);
    assert_eq!(done[0]["outcome"], "completed");
    assert_eq!(done[1]["error"], "Cancelled");
    let sibling_records = lh_testkit::records(&sibling_log);
    let done = dones(&sibling_records);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "completed");
    assert!(done[0]["error"].is_null());
    assert_eq!(provider.finish().len(), 2);
    assert_eq!(sibling_provider.finish().len(), 1);
}

/// Control options and malformed tokens use the usual CLI errors, and status
/// refuses unknown ids, paths and empty directories; none creates a session.
#[test]
fn control_options_malformed_tokens_and_unknown_sessions_are_refused() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let run = |args: &str| {
        invoke(
            tmp.path(),
            &args.split(' ').collect::<Vec<_>>(),
            None,
            &mut [],
        )
    };
    let invalid = [
        "status",
        "send --no-config --target opaque --prompt a",
        "run --no-config --session new --prompt a",
        "status --no-config --config x --session x",
        "status --session unknown --name forbidden",
        "status --session unknown --model forbidden",
        "send --prompt missing",
        "send --target opaque",
        "send --target opaque --prompt a --prompt-file -",
        "send --target opaque --prompt a --session unknown",
        "send --target opaque --prompt a --profile fixture",
        "cancel",
        "cancel --target opaque --session unknown",
        "cancel --target opaque --prompt forbidden",
        "cancel --target opaque --auto",
    ];
    for args in invalid {
        rejected(run(args), 2, "InvalidInvocation");
    }
    for token in ["not-a-target", "{}"] {
        rejected(
            run(&format!("send --target {token} --prompt admitted")),
            1,
            "InvalidTarget",
        );
        rejected(run(&format!("cancel --target {token}")), 1, "InvalidTarget");
    }
    assert!(!tmp.path().join("state/lh/sessions").exists());
    let unknown = tmp.path().join("must-not-exist");
    let empty = tmp.path().join("empty-directory");
    fs::create_dir(&empty).unwrap();
    for argument in [
        "unknown-control-id",
        unknown.to_str().unwrap(),
        empty.to_str().unwrap(),
    ] {
        let output = run(&format!("status --session {argument}"));
        assert_eq!(output.status.code(), Some(1), "{argument}: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).starts_with("lh: "),
            "{output:?}"
        );
        assert!(!unknown.exists());
        assert!(
            !tmp.path()
                .join("state/lh/sessions/unknown-control-id")
                .exists()
        );
        assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    }
}

/// These acceptance cases use the public binary and loopback provider only;
/// no terminal or internal owner/admission helpers supply expected behavior.
struct Script(std::process::Child);
impl Script {
    fn start(root: &Path, args: &[&str]) -> Self {
        let mut command = crate::lh(root);
        command
            .args(args)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root);
        let piped = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self(piped.spawn().unwrap())
    }
    fn finish(mut self) -> Output {
        let finished = lh_testkit::until(|| self.0.try_wait().unwrap().is_some());
        assert!(finished, "script did not finish");
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        use std::io::Read;
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut stdout)
            .unwrap();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status: self.0.wait().unwrap(),
            stdout,
            stderr,
        }
    }
}
impl Drop for Script {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn tree(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
    let mut found = std::collections::BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let bytes = kind.is_file().then(|| fs::read(&path).unwrap());
            found.insert(path.strip_prefix(root).unwrap().to_owned(), bytes);
            if kind.is_dir() {
                dirs.push(path);
            }
        }
    }
    found
}
#[test]
fn help_aliases_and_argument_errors_work_without_configuration_or_files() {
    let tmp = lh_testkit::tempdir();
    let before = tree(tmp.path());
    let mut general = None;
    for args in [["--help"], ["-h"], ["help"]] {
        let output = invoke(tmp.path(), &args, None, &mut []);
        lh_testkit::succeeded(&output);
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(&format!("Session format: {}.", lh_host::session::VERSION)));
        assert!(!text.contains("host directory") && !text.contains("memory-only"));
        assert!(text.contains("6 stale target") && text.contains("xhigh, max"));
        if let Some(expected) = &general {
            assert_eq!(&text, expected);
        }
        general = Some(text);
    }
    for args in [["run", "--help"], ["run", "-h"], ["help", "run"]] {
        let output = invoke(tmp.path(), &args, None, &mut []);
        lh_testkit::succeeded(&output);
        let text = String::from_utf8(output.stdout).unwrap();
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.starts_with("lh run [--config FILE]"));
        assert!(flat.contains("ID|DIR|NAME") && flat.contains("--session new"));
    }
    for (args, argument) in [
        ("run --sesion x", "--sesion"),
        (
            "run --session new --prompt a --effort maximum",
            "--effort maximum",
        ),
        ("run --session new --prompt", "--prompt"),
        ("run --prompt a", "--session"),
    ] {
        let args: Vec<_> = args.split(' ').collect();
        let output = invoke(tmp.path(), &args, None, &mut []);
        assert_eq!(output.status.code(), Some(2));
        let error = String::from_utf8_lossy(&output.stderr);
        let usage = error.contains(argument) && error.contains("lh run [--config FILE]");
        assert!(usage, "{error}");
    }
    assert_eq!(tree(tmp.path()), before);
}
#[test]
fn config_free_controls_never_start_or_create_anything_without_a_live_authority() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    fs::write(tmp.path().join("config/lh/config.yaml"), b"{broken config").unwrap();
    let before = tree(tmp.path());
    for argument in ["unknown", "./absent"] {
        let args = ["status", "--no-config", "--session", argument];
        let output = invoke_without_config_home(tmp.path(), &args, Stdio::piped());
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("ConfigPathUnavailable"));
        assert_eq!(tree(tmp.path()), before);
        assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
    }
}
#[test]
fn live_config_free_controls_without_home_preserve_exact_targets_and_send_requires_config() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "must be cancelled")]);
    configure(tmp.path(), &provider.url());
    let caller = Script::start(
        tmp.path(),
        &["run", "--session", "new", "--prompt", "first"],
    );
    provider.arrived(0, &mut []);
    let session = session_path(tmp.path());
    let argument = session.to_str().unwrap();
    let log = session.join("conversation.jsonl");
    let observed = status(tmp.path(), argument, &mut []);
    assert!(observed["busy"].as_u64().is_some());
    assert_eq!(observed["log"]["bytes"], fs::metadata(&log).unwrap().len());
    let target = observed["target"].as_str().unwrap();
    let cfg = tmp.path().join("config/lh/config.yaml");
    fs::write(&cfg, b"{broken config").unwrap();
    let before = tree(tmp.path());
    let homeless = |args: &[&str]| invoke_without_config_home(tmp.path(), args, Stdio::piped());
    assert_eq!(
        success(homeless(&["status", "--no-config", "--session", argument])),
        observed
    );
    let send = ["send", "--target", target, "--prompt", "must not queue"];
    for args in [&["status", "--session", argument][..], &send] {
        rejected(homeless(args), 1, "ConfigPathUnavailable");
    }
    // Tokens are observations, not credentials. A different run or authority
    // must refuse even though the syntax is otherwise perfectly valid.
    let bytes = lh_core::base64::decode(target.strip_prefix("lh1.").unwrap()).unwrap();
    let original: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(original.get("seen").is_none());
    let other = json!("other-authority");
    for (field, value, name) in [
        ("run", json!(u64::MAX), "RuntimeChanged"),
        ("incarnation", other, "RuntimeIncarnation"),
    ] {
        let mut stale = original.clone();
        stale[field] = value;
        let token = format!(
            "lh1.{}",
            lh_core::base64::encode(&serde_json::to_vec(&stale).unwrap())
        );
        rejected(
            homeless(&["cancel", "--no-config", "--target", &token]),
            6,
            name,
        );
    }
    assert_eq!(
        tree(tmp.path()),
        before,
        "passive/refused controls changed files"
    );
    let cancelled = success(homeless(&["cancel", "--no-config", "--target", target]));
    let expected = json!({"version":1,"type":"cancel","run":observed["busy"],"requested":true});
    assert_eq!(cancelled, expected);
    provider.expect_closed();
    let output = caller.finish();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let id = session.file_name().unwrap().to_str().unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("lh: session {id}\n")));
    let records = lh_testkit::records(&log);
    assert_eq!(kinds(&records, "accepted"), 1);
    assert_eq!(kinds(&records, "started"), 1);
    assert_eq!(provider.finish().len(), 1);
}
#[test]
fn config_free_cancel_without_home_reports_lost_output_as_uncertain() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "must be cancelled")]);
    configure(tmp.path(), &provider.url());
    let args = [
        "run",
        "--session",
        "new",
        "--prompt",
        "cancel without config location",
    ];
    let caller = Script::start(tmp.path(), &args);
    provider.arrived(0, &mut []);
    let session = session_path(tmp.path());
    let args = [
        "status",
        "--no-config",
        "--session",
        session.to_str().unwrap(),
    ];
    let observed = success(invoke_without_config_home(
        tmp.path(),
        &args,
        Stdio::piped(),
    ));
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let args = [
        "cancel",
        "--no-config",
        "--target",
        observed["target"].as_str().unwrap(),
    ];
    let output = invoke_without_config_home(tmp.path(), &args, Stdio::from(OwnedFd::from(writer)));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("outcome may be unknown; shared work may still run."),
        "{output:?}"
    );
    rejected(output, 1, "BrokenPipe");
    provider.expect_closed();
    let output = caller.finish();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let records = lh_testkit::records(&session.join("conversation.jsonl"));
    assert_eq!(
        (kinds(&records, "accepted"), kinds(&records, "started")),
        (1, 1)
    );
    let done = dones(&records);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    // A lost cancel reply does not resubmit work.
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn rooted_new_session_prints_only_its_new_reply_and_unique_names_resolve_exactly() {
    let tmp = lh_testkit::tempdir();
    let provider =
        shared::Provider::start(vec![chat(None, "first reply"), chat(None, "second reply")]);
    configure(tmp.path(), &provider.url());
    let args = [
        "run",
        "--session",
        "new",
        "--name",
        "unique label",
        "--prompt",
        "first input",
    ];
    let first = Script::start(tmp.path(), &args);
    provider.arrived(0, &mut []);
    provider.reply();
    let output = first.finish();
    lh_testkit::succeeded(&output);
    assert_eq!(output.stdout, b"first reply\n");
    let session = session_path(tmp.path());
    let id = session.file_name().unwrap().to_str().unwrap();
    // The rooted id comes first; the fixture's plaintext endpoint adds only
    // its warning, as JSON.
    let stderr = String::from_utf8(output.stderr).unwrap();
    let mut lines = stderr.lines();
    assert_eq!(lines.next(), Some(format!("lh: session {id}").as_str()));
    let warning = |line: &str| serde_json::from_str::<Value>(line).unwrap()["type"] == "warning";
    assert!(lines.all(warning), "{stderr}");
    let args = [
        "run",
        "--session",
        "unique label",
        "--prompt",
        "second input",
        "--json",
    ];
    let resumed = Script::start(tmp.path(), &args);
    provider.arrived(1, &mut []);
    provider.reply();
    let output = resumed.finish();
    lh_testkit::succeeded(&output);
    let lines = output
        .stdout
        .split(|b| *b == b'\n')
        .filter(|s| !s.is_empty());
    let events: Vec<Value> = lines.map(|s| serde_json::from_slice(s).unwrap()).collect();
    let encoded = String::from_utf8_lossy(&output.stdout);
    let replayed = encoded.contains("first input") || encoded.contains("first reply");
    assert!(
        !replayed && encoded.contains("second reply"),
        "history replayed: {encoded}"
    );
    assert_eq!(kinds(&events, "done"), 1);
    // Copy literal completed bytes to a second physical session. An exact id
    // still wins; a duplicate recorded name must never pick either session.
    let second = tmp.path().join("state/lh/sessions/duplicate");
    lh_host::file::Directory::create(&second).unwrap();
    let log = session.join("conversation.jsonl");
    fs::copy(&log, second.join("conversation.jsonl")).unwrap();
    let before = fs::read(&log).unwrap();
    let args = [
        "run",
        "--session",
        "unique label",
        "--prompt",
        "never admitted",
    ];
    rejected(
        invoke(tmp.path(), &args, None, &mut []),
        1,
        "AmbiguousSession",
    );
    assert_eq!(fs::read(&log).unwrap(), before);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn run_reports_rooted_id_and_progress_on_a_real_tty_without_opening_the_ui() {
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![chat(None, "tty reply")]);
    configure(tmp.path(), &provider.url());
    let mut caller = Pty::start(
        tmp.path(),
        &["run", "--session", "new", "--prompt", "tty input"],
    );
    provider.arrived(0, &mut [&mut caller]);
    caller.until("lh: running");
    let session = session_path(tmp.path());
    let id = session.file_name().unwrap().to_str().unwrap();
    assert!(caller.output.contains(&format!("lh: session {id}")));
    provider.reply();
    caller.until("tty reply");
    assert!(lh_testkit::until(|| {
        caller.read();
        caller.child.try_wait().unwrap().is_some()
    }));
    assert!(caller.child.wait().unwrap().success());
    assert_eq!(provider.finish().len(), 1);
}
