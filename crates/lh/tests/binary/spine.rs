//! A headless client of the daemon keeps a shell turn and comes back to its exact context.
use crate::command::output;
use lh_testkit::{
    Peer, body, call, chat, default_shell, profile_wire, response, sh, single, succeeded, tempdir,
    write,
};
use serde_json::json;

/// Two invocations, one session: the second sees the first turn, tools included.
#[test]
fn shell_turn_then_resume_has_first_turn_context() {
    let root = tempdir();
    let peer = Peer::start(vec![
        response(&chat(Some(json!([call(0, "c", "printf first-shell")])))),
        response(&chat(None)),
        response(&chat(None)),
    ]);
    let mut p = profile_wire("m", &peer.url, "chat_completions");
    p["shells"] = default_shell(sh());
    write(&root.path().join("config.json"), single(p));
    let (owner, _connection) = crate::daemon::Owner::start(root.path());
    let mut session = String::from("new");

    for prompt in ["first prompt", "second prompt"] {
        let mut command = crate::lh(root.path());
        command
            .args(["run", "--state-dir"])
            .arg(&owner.state)
            .args(["--session", &session, "--prompt", prompt]);
        if session == "new" {
            command.arg("--auto");
        }

        let result = output(&mut command);
        succeeded(&result);
        assert_eq!(String::from_utf8(result.stdout).unwrap(), "finished\n");

        // A new session's id is said apart from the reply.
        if session == "new" {
            let said = String::from_utf8(result.stderr).unwrap();
            session = said.trim().strip_prefix("session ").unwrap().into();
        }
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
    assert!(
        owner
            .state
            .join("sessions")
            .join(&session)
            .join("log.jsonl")
            .is_file()
    );
}
