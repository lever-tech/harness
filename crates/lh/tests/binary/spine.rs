//! The opt-in actor persists a shell turn and reopens its exact context.
use lh_testkit::{Peer, body, call, chat, config, output, response, sh, succeeded, tempdir, write};
use serde_json::json;

/// Two independent invocations reuse the log, including the first turn's tools.
#[test]
fn shell_turn_then_resume_has_first_turn_context() {
    let root = tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "c", "printf first-shell")])))),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    write(
        &root.path().join("config.json"),
        config(json!({
            "endpoint":peer.url,"model":"m","wire":"chat_completions","shell":sh()
        })),
    );
    for prompt in ["first prompt", "second prompt"] {
        let result = output(crate::lh(root.path()).env("LH_SPINE", "1").args([
            "run",
            "--config",
            "config.json",
            "--session",
            "./session",
            "--auto",
            "--prompt",
            prompt,
        ]));
        succeeded(&result);
        assert_eq!(String::from_utf8(result.stdout).unwrap(), "finished\n");
    }
    let requests = peer.finish();
    let messages = body(&requests[2])["messages"].as_array().unwrap().clone();
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == "first prompt")
    );
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "user" && message["content"] == "second prompt")
    );
    assert!(messages.iter().any(|message| message["role"] == "tool"
        && message["content"].as_str().unwrap().contains("first-shell")));
    assert!(root.path().join("session/log.jsonl").is_file());
}
