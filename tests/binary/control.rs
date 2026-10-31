//! One-shot controls exercise the real CLI and the terminal's shared authority.
//! Nested under tui.rs only to reuse its PTY and gated offline provider.
use super::{Pty, chat, configure, ready, session_path, shared};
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
    let mut child = crate::lh(root)
        .args(args)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", root)
        .stdin(match input {
            Some(path) => Stdio::from(File::open(path).unwrap()),
            None => Stdio::null(),
        })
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
    assert_eq!(
        serde_json::to_vec(&value).unwrap().len() + 1,
        output.stdout.len(),
        "response must be one compact JSON line"
    );
    value
}

fn rejected(output: Output, code: i32, name: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).starts_with(&format!("lh: {name}")),
        "{output:?}"
    );
}

fn status(root: &Path, session: &str, views: &mut [&mut Pty]) -> Value {
    success(invoke(root, &["status", "--session", session], None, views))
}

#[test]
fn busy_status_is_read_only_and_file_or_stdin_send_survives_its_caller() {
    if !shared::shell_available() {
        return;
    }
    for from_stdin in [false, true] {
        let tmp = lh_testkit::tempdir();
        let provider = shared::Provider::start(vec![
            chat(None, "initial control reply"),
            chat(None, "detached sender input consumed"),
            chat(None, "both detached sends consumed"),
        ]);
        configure(tmp.path(), &provider.url());
        let mut terminal = Pty::start(tmp.path(), &["--name", "unchanged control name"]);
        terminal.until(&ready());
        terminal.send(b"initial control prompt\r");
        provider.arrived(0, &mut [&mut terminal]);
        terminal.until_running();
        let session = session_path(tmp.path());
        let log = session.join("conversation.jsonl");
        let before = fs::read(&log).unwrap();
        let observed = status(tmp.path(), session.to_str().unwrap(), &mut [&mut terminal]);
        assert!(observed["busy"].as_u64().unwrap() > 0);
        assert!(observed["seen"].is_null() || observed["seen"].as_u64().is_some());
        let target = observed["target"].as_str().unwrap();
        assert!(!target.is_empty());
        assert_eq!(
            observed,
            json!({"version":1,"type":"status","busy":observed["busy"],
                "seen":observed["seen"],"queued":0,"questions":0,"target":target})
        );
        assert_eq!(
            status(
                tmp.path(),
                session.file_name().unwrap().to_str().unwrap(),
                &mut [&mut terminal]
            ),
            observed
        );
        assert_eq!(fs::read(&log).unwrap(), before, "status mutated the log");

        let queued = "evidence from an exited sender\nsecond line stays exact";
        let prompt = tmp.path().join("evidence.txt");
        fs::write(&prompt, queued).unwrap();
        let accepted = success(invoke(
            tmp.path(),
            &[
                "send",
                "--config",
                "config/lh/config.yaml",
                "--target",
                target,
                "--prompt-file",
                if from_stdin {
                    "-"
                } else {
                    prompt.to_str().unwrap()
                },
            ],
            from_stdin.then_some(prompt.as_path()),
            &mut [&mut terminal],
        ));
        let receipt = &accepted["receipt"];
        assert!(!receipt["client"].as_str().unwrap().is_empty());
        assert!(receipt["id"].as_u64().unwrap() > 0);
        assert_eq!(
            accepted,
            json!({"version":1,"type":"accepted","receipt":{
                "client":receipt["client"],"id":receipt["id"],
                "run":observed["busy"],"queued":true}})
        );
        let waiting = status(tmp.path(), session.to_str().unwrap(), &mut [&mut terminal]);
        let mut expected = observed.clone();
        expected["queued"] = json!(1);
        assert_eq!(waiting, expected);
        assert_eq!(
            fs::read(&log).unwrap(),
            before,
            "admission wrote history early"
        );

        // Reuse the original target after ordinary progress in the same run.
        provider.reply();
        provider.arrived(1, &mut [&mut terminal]);
        let progressed = status(tmp.path(), session.to_str().unwrap(), &mut [&mut terminal]);
        assert_eq!(progressed["busy"], observed["busy"]);
        assert!(progressed["seen"].as_u64().unwrap() > observed["seen"].as_u64().unwrap());
        let later_prompt = "ordinary send using the original busy target";
        let later = success(invoke(
            tmp.path(),
            &["send", "--target", target, "--prompt", later_prompt],
            None,
            &mut [&mut terminal],
        ));
        assert_eq!(later["type"], "accepted");
        assert_eq!(later["receipt"]["run"], observed["busy"]);
        assert_eq!(later["receipt"]["queued"], true);

        // Both senders and the last receiving view leave before work finishes.
        assert!(lh_testkit::runtime_socket(tmp.path()).is_some());
        terminal.quit();
        provider.reply();
        provider.arrived(2, &mut []);
        provider.reply();
        assert!(
            lh_testkit::until(|| lh_testkit::runtime_socket(tmp.path()).is_none()),
            "accepted work did not finish and release its runtime"
        );
        if !from_stdin {
            let completed = fs::read(&log).unwrap();
            for args in [
                vec!["send", "--target", target, "--prompt", "must not restart"],
                vec!["cancel", "--target", target],
            ] {
                rejected(
                    invoke(tmp.path(), &args, None, &mut []),
                    1,
                    "RuntimeIncarnation",
                );
            }
            assert_eq!(fs::read(&log).unwrap(), completed);
        }
        let idle = status(tmp.path(), session.to_str().unwrap(), &mut []);
        assert_eq!(
            idle,
            json!({"version":1,"type":"status","busy":null,
                "seen":idle["seen"],"queued":0,"questions":0,"target":null})
        );
        let records = lh_testkit::records(&log);
        let users: Vec<_> = records
            .iter()
            .filter(|record| record["message"]["role"] == "user")
            .map(|record| record["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["initial control prompt", queued, later_prompt]);
        assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 1);
        let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["outcome"], "completed");
        let requests = provider.finish();
        assert_eq!(requests.len(), 3, "sender disconnect duplicated inference");
        let body = lh_testkit::body(&requests[2]);
        let users: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["initial control prompt", queued, later_prompt]);
    }
}

#[test]
fn lost_receipt_output_preserves_one_orphan_for_a_real_receiving_view() {
    if !shared::shell_available() {
        return;
    }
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
    let output = invoke_to(
        tmp.path(),
        &["send", "--target", target, "--prompt", queued],
        None,
        &mut [],
        Stdio::from(OwnedFd::from(writer)),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("outcome may be unknown; shared work may still run."),
        "{output:?}"
    );
    rejected(output, 1, "BrokenPipe");
    let waiting = status(tmp.path(), session.to_str().unwrap(), &mut []);
    let mut expected = observed.clone();
    expected["queued"] = json!(1);
    assert_eq!(
        waiting, expected,
        "lost output retried or cancelled admission"
    );
    let cancelled = success(invoke(
        tmp.path(),
        &["cancel", "--target", target],
        None,
        &mut [],
    ));
    assert_eq!(
        cancelled,
        json!({"version":1,"type":"cancel","run":observed["busy"],"requested":true})
    );
    provider.expect_closed();
    assert!(lh_testkit::until(|| {
        let snapshot = status(tmp.path(), session.to_str().unwrap(), &mut []);
        if snapshot["busy"].is_null() {
            assert_eq!(snapshot["queued"], 0);
            assert!(snapshot["target"].is_null());
            true
        } else {
            assert_eq!(snapshot["busy"], observed["busy"]);
            false
        }
    }));
    assert!(
        lh_testkit::runtime_socket(tmp.path()).is_some(),
        "orphan was discarded"
    );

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
    let records = lh_testkit::records(&log);
    let users: Vec<_> = records
        .iter()
        .filter(|record| record["message"]["role"] == "user")
        .map(|record| record["message"]["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        users,
        ["root before lost receipt"],
        "orphan executed instead of returning"
    );
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["error"], "Cancelled");
    assert_eq!(
        provider.finish().len(),
        1,
        "lost receipt duplicated inference"
    );
}

#[test]
fn stale_targets_refuse_live_successors_and_exact_cancel_spares_a_sibling() {
    if !shared::shell_available() {
        return;
    }
    let tmp = lh_testkit::tempdir();
    let provider = shared::Provider::start(vec![
        chat(None, "first run completed"),
        chat(None, "cancelled successor must not complete"),
    ]);
    let sibling_provider = shared::Provider::start(vec![chat(None, "sibling completed normally")]);
    configure(tmp.path(), &provider.url());
    let sibling_config = tmp.path().join("sibling.json");
    let config_path = tmp.path().join("config/lh/config.yaml");
    let mut config: Value = serde_json::from_slice(&fs::read(config_path).unwrap()).unwrap();
    config["profiles"]["fixture"]["endpoint"] = json!(sibling_provider.url());
    lh_testkit::write(&sibling_config, config);

    let mut terminal = Pty::start(tmp.path(), &[]);
    terminal.until(&ready());
    terminal.send(b"first control run\r");
    provider.arrived(0, &mut [&mut terminal]);
    let session = session_path(tmp.path());
    let old = status(tmp.path(), session.to_str().unwrap(), &mut [&mut terminal]);
    provider.reply();
    terminal.until("first run completed");
    terminal.idle();
    terminal.send(b"live successor run\r");
    provider.arrived(1, &mut [&mut terminal]);
    provider.stream_text(1, "the exact successor connection is live");
    terminal.until("the exact successor connection is live");

    let sibling_session = tmp.path().join("state/lh/sessions/control-sibling");
    let mut sibling = Pty::start(
        tmp.path(),
        &[
            "--config",
            sibling_config.to_str().unwrap(),
            "--session",
            sibling_session.to_str().unwrap(),
        ],
    );
    sibling.until(&ready());
    sibling.send(b"independent sibling work\r");
    sibling_provider.arrived(0, &mut [&mut terminal, &mut sibling]);
    let mut views = [&mut terminal, &mut sibling];
    let current = status(tmp.path(), session.to_str().unwrap(), &mut views);
    let other = status(tmp.path(), sibling_session.to_str().unwrap(), &mut views);
    assert_ne!(current["busy"], old["busy"]);
    assert_ne!(current["target"], other["target"]);
    let log = session.join("conversation.jsonl");
    let before = fs::read(&log).unwrap();
    let sibling_log = sibling_session.join("conversation.jsonl");
    let sibling_before = fs::read(&sibling_log).unwrap();
    let stale = old["target"].as_str().unwrap();
    for args in [
        vec!["send", "--target", stale, "--prompt", "must never queue"],
        vec!["cancel", "--target", stale],
    ] {
        rejected(
            invoke(tmp.path(), &args, None, &mut views),
            1,
            "RuntimeChanged",
        );
    }
    assert_eq!(
        status(tmp.path(), session.to_str().unwrap(), &mut views),
        current
    );
    assert_eq!(fs::read(&log).unwrap(), before);
    let cancelled = success(invoke(
        tmp.path(),
        &["cancel", "--target", current["target"].as_str().unwrap()],
        None,
        &mut views,
    ));
    assert_eq!(
        cancelled,
        json!({"version":1,"type":"cancel","run":current["busy"],"requested":true})
    );
    terminal.until("cancelled · ");
    terminal.idle();
    provider.expect_closed();
    assert_eq!(fs::read(&sibling_log).unwrap(), sibling_before);
    assert_eq!(
        status(
            tmp.path(),
            sibling_session.to_str().unwrap(),
            &mut [&mut sibling]
        ),
        other
    );
    sibling_provider.reply();
    sibling.until("sibling completed normally");
    sibling.idle();
    terminal.quit();
    sibling.quit();
    let records = lh_testkit::records(&log);
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), 2);
    assert_eq!(done[0]["outcome"], "completed");
    assert_eq!(done[1]["error"], "Cancelled");
    let sibling_records = lh_testkit::records(&sibling_log);
    let done: Vec<_> = sibling_records
        .iter()
        .filter(|r| r["type"] == "done")
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "completed");
    assert!(done[0]["error"].is_null());
    assert_eq!(provider.finish().len(), 2);
    assert_eq!(sibling_provider.finish().len(), 1);
}

#[test]
fn status_refuses_unknown_ids_paths_and_empty_directories_without_creating_sessions() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let unknown = tmp.path().join("must-not-exist");
    let empty = tmp.path().join("empty-directory");
    fs::create_dir(&empty).unwrap();
    for argument in [
        "unknown-control-id",
        unknown.to_str().unwrap(),
        empty.to_str().unwrap(),
    ] {
        let output = invoke(
            tmp.path(),
            &["status", "--session", argument],
            None,
            &mut [],
        );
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

#[test]
fn control_options_and_malformed_tokens_use_the_usual_cli_errors() {
    let tmp = lh_testkit::tempdir();
    configure(tmp.path(), "http://127.0.0.1:1/model");
    let invalid: &[&[&str]] = &[
        &["status"],
        &["status", "--session", "unknown", "--name", "forbidden"],
        &["status", "--session", "unknown", "--model", "forbidden"],
        &["send", "--prompt", "missing target"],
        &["send", "--target", "opaque"],
        &[
            "send",
            "--target",
            "opaque",
            "--prompt",
            "a",
            "--prompt-file",
            "-",
        ],
        &[
            "send",
            "--target",
            "opaque",
            "--prompt",
            "a",
            "--session",
            "unknown",
        ],
        &[
            "send",
            "--target",
            "opaque",
            "--prompt",
            "a",
            "--profile",
            "fixture",
        ],
        &["cancel"],
        &["cancel", "--target", "opaque", "--session", "unknown"],
        &["cancel", "--target", "opaque", "--prompt", "forbidden"],
        &["cancel", "--target", "opaque", "--auto"],
    ];
    for args in invalid {
        rejected(
            invoke(tmp.path(), args, None, &mut []),
            2,
            "InvalidInvocation",
        );
    }
    for token in ["not-a-target", "{}"] {
        for args in [
            vec!["send", "--target", token, "--prompt", "not admitted"],
            vec!["cancel", "--target", token],
        ] {
            rejected(invoke(tmp.path(), &args, None, &mut []), 1, "InvalidTarget");
        }
    }
    assert!(!tmp.path().join("state/lh/sessions").exists());
}
