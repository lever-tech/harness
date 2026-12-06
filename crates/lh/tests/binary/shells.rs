//! `--shell [NAME=]VALUE`, `hidden: true` and a shell that reads its
//! command on stdin, through the built binary and the owner it starts.
use super::daemon::{self, Owner};
use lh_session::protocol::{Down, Up};
use lh_testkit::{
    Captured, Peer, body, chat, default_shell, profile, response, sh, shell_entry, single, tempdir,
    tool_call, write,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What one shell's tool runs through, as the profile writes it: the POSIX
/// shell, whose commands go where its target says.
fn through(target: &Path) -> String {
    format!("env -C {target} /bin/sh -c", target = target.display())
}

/// The line a note gives one shell: what its commands are the last argument
/// of, and the directory they run in.
fn note(name: &str, launcher: &str, cwd: &Path) -> String {
    let cwd = cwd.display();

    format!("[`{name}`: commands run as the last argument of `{launcher} (cwd: {cwd})`]")
}

/// The messages the person wrote, in order: a note is one of them.
fn said(request: &Captured) -> Vec<String> {
    let messages = body(request)["messages"].clone();
    let texts = messages.as_array().unwrap().iter();

    texts
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect()
}

/// What the model reads of the last result in `request`, which must be a
/// tool's.
fn tool_said(request: &Captured) -> String {
    let messages = body(request)["messages"].clone();
    let last = messages.as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "tool", "{last}");

    last["content"].as_str().unwrap().to_owned()
}

/// A shell call of the tool `name`, whose command is `command`.
fn shell_call(name: &str, index: usize, id: &str, command: &str) -> Value {
    let arguments = json!({"command": command}).to_string();

    json!({"index": index, "id": id, "type": "function",
        "function": {"name": name, "arguments": arguments}})
}

/// A directory beside the root, made and read whole.
fn directory(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    std::fs::create_dir(&path).unwrap();

    path.canonicalize().unwrap()
}

#[test]
fn a_first_shell_asked_for_runs_where_its_unnamed_value_says() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let elsewhere = directory(root.path(), "elsewhere");
    let mut p = profile("m", &provider.url);
    p["shells"] = default_shell(sh());
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
        "--shell",
    ]);
    command.arg(&elsewhere);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    // The shell the profile names none of is the first, and the value with
    // no name is its target.
    let requests = provider.finish();
    let launcher = through(&elsewhere);
    assert_eq!(
        said(&requests[0]),
        [note("shell", &launcher, &elsewhere), "go".into()]
    );
}

#[test]
fn a_named_shell_asked_for_runs_where_its_value_says() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let elsewhere = directory(root.path(), "elsewhere");
    let mut p = profile("m", &provider.url);
    p["shells"] = json!([shell_entry("one", sh()), shell_entry("two", sh())]);
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
        "--shell",
    ]);
    command.arg(format!("two={}", elsewhere.display()));
    lh_testkit::succeeded(&crate::command::output(&mut command));

    // The shell it names runs where the value says, and the other where the
    // profile and the client's directory say. One note says both.
    let requests = provider.finish();
    let here = root.path().canonicalize().unwrap();
    let both = format!(
        "{}\n{}",
        note("one", &through(&here), &here),
        note("two", &through(&elsewhere), &elsewhere)
    );
    assert_eq!(said(&requests[0]), [both, "go".into()]);
}

#[test]
fn a_shell_asked_for_updates_an_existing_session() {
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let root = tempdir();
    let elsewhere = directory(root.path(), "elsewhere");
    let mut p = profile("m", &provider.url);
    p["shells"] = default_shell(sh());
    write(&root.path().join("config.json"), single(p));

    // The session first, without a shell override.
    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    // Passing --shell on the existing session settles it via Up::Set before the prompt.
    let mut again = crate::lh(root.path());
    again.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "again",
        "--shell",
    ]);
    again.arg(&elsewhere);
    lh_testkit::succeeded(&crate::command::output(&mut again));

    let requests = provider.finish();
    let launcher = through(&elsewhere);
    let messages = said(&requests[1]);
    assert!(messages.contains(&"go".to_owned()), "{messages:?}");
    assert!(
        messages
            .iter()
            .any(|m| { m.contains("the tool `shell` changed:") && m.contains(&launcher) }),
        "{messages:?}"
    );
}

#[test]
fn a_hidden_profile_is_left_out_of_the_list_and_started_by_its_name() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let mut shown = profile("m", &provider.url);
    shown["shells"] = default_shell(sh());
    let mut quiet = profile("quiet-model", &provider.url);
    quiet["shells"] = default_shell(sh());
    quiet["hidden"] = json!(true);
    write(
        &root.path().join("config.json"),
        json!({"profiles": {"shown": shown, "quiet": quiet}}),
    );

    // The list a person picks from is the profiles that do not say so.
    let (_owner, mut client) = Owner::start(root.path());
    client.send(&Up::Profiles { tag: 3 }).unwrap();
    let listed = loop {
        if let Down::Profiles { tag: 3, profiles } = daemon::next(&client) {
            break profiles;
        }
    };
    let names: Vec<_> = listed.into_iter().map(|offer| offer.name).collect();
    assert_eq!(names, ["shown"]);
    drop(client);

    // Named, it is a profile as any other.
    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--profile",
        "quiet",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    let requests = provider.finish();
    assert_eq!(body(&requests[0])["model"], "quiet-model");
}

#[test]
fn a_hidden_profile_is_reached_by_an_agent_that_names_it() {
    let lead = Peer::start(vec![
        response(&chat(Some(json!([
            tool_call(
                0,
                "send",
                "agent",
                json!({"action": "send", "name": "w", "profile": "quiet", "prompt": "look"})
            ),
            tool_call(
                1,
                "wait",
                "agent",
                json!({"action": "wait", "names": ["w"]})
            ),
        ])))),
        response(&chat(None)),
    ]);
    let quiet = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let mut shown = profile("m", &lead.url);
    shown["shells"] = default_shell(sh());
    shown["policy"] = json!({"agent": "allow"});
    shown["agents"] = json!(["quiet"]);
    let mut quiet_profile = profile("quiet-model", &quiet.url);
    quiet_profile["shells"] = default_shell(sh());
    quiet_profile["policy"] = json!({"agent": "allow"});
    quiet_profile["hidden"] = json!(true);
    write(
        &root.path().join("config.json"),
        json!({"profiles": {"shown": shown, "quiet": quiet_profile}}),
    );

    // A hidden profile is no less startable by the agent tool.
    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--profile",
        "shown",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    let requests = quiet.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(body(&requests[0])["model"], "quiet-model");
}

#[test]
fn a_shell_that_reads_its_command_on_stdin_runs_it() {
    let calls = json!([shell_call("sh", 0, "one", "printf 'from stdin'")]);
    let provider = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let root = tempdir();
    let mut p = profile("m", &provider.url);
    p["shells"] = json!([shell_entry(
        "sh",
        json!({"command": ["/bin/sh"], "input": "stdin"})
    )]);
    p["policy"] = json!({"sh": "allow"});
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    // `/bin/sh` with no argument of its own runs what its stdin holds.
    let requests = provider.finish();
    assert_eq!(tool_said(&requests[1]), "exit 0\n\nfrom stdin");
}

#[test]
fn unnamed_shell_on_existing_session_updates_profiles_first_shell_and_rejects_multiple() {
    let provider = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
    let root = tempdir();
    let elsewhere = directory(root.path(), "elsewhere");
    let mut p = profile("m", &provider.url);
    p["shells"] = json!([shell_entry("one", sh()), shell_entry("two", sh())]);
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    // More than one --shell on an existing session is refused with exit 2.
    let mut multi = crate::lh(root.path());
    multi.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "no",
        "--shell",
    ]);
    multi.arg(format!("one={}", elsewhere.display()));
    multi.arg("--shell");
    multi.arg(format!("two={}", elsewhere.display()));
    let refused = crate::command::output(&mut multi);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("at most one --shell"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // Unnamed --shell VALUE updates the profile's first shell (`one`), not hardcoded `shell`.
    let mut again = crate::lh(root.path());
    again.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "again",
        "--shell",
    ]);
    again.arg(&elsewhere);
    lh_testkit::succeeded(&crate::command::output(&mut again));

    let requests = provider.finish();
    let messages = said(&requests[1]);
    assert!(messages.contains(&"go".to_owned()), "{messages:?}");
    let launcher = through(&elsewhere);
    assert!(
        messages
            .iter()
            .any(|m| { m.contains("the tool `one` changed:") && m.contains(&launcher) }),
        "{messages:?}"
    );
}

#[test]
fn a_stdin_shell_reads_bare_load_directly_without_spawning() {
    let calls = json!([{
        "index": 0, "id": "one", "type": "function",
        "function": {"name": "sh", "arguments": json!({"read": "docs/note.txt"}).to_string()}
    }]);
    let provider = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let root = tempdir();
    let docs = directory(root.path(), "docs");
    std::fs::write(docs.join("note.txt"), "hello from mount\n").unwrap();
    let mut p = profile("m", &provider.url);
    p["shells"] = json!([shell_entry(
        "sh",
        json!({"command": ["/bin/sh"], "input": "stdin"})
    )]);
    p["mounts"] = json!({"docs": docs});
    p["policy"] = json!({"sh": "allow"});
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    let requests = provider.finish();
    assert_eq!(tool_said(&requests[1]), "exit 0\n\nhello from mount\n");
}

#[test]
fn a_shell_less_profile_omits_skills_and_root_and_advertises_agent_descriptions() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = tempdir();
    let docs = directory(root.path(), "docs");
    std::fs::create_dir(docs.join("skill")).unwrap();
    std::fs::write(
        docs.join("skill/SKILL.md"),
        "---\ndescription: A skill.\n---\n",
    )
    .unwrap();
    let cfg = format!(
        "profiles:\n  lead:\n    model: {{id: m, provider: {{endpoint: {}, allow_http: true}}}}\n    shells: []\n    mounts: {{docs: {}}}\n    agents: [quiet]\n  quiet:\n    model: {{id: m, provider: {{endpoint: {}, allow_http: true}}}}\n    description: Quiet helper\n",
        provider.url,
        docs.display(),
        provider.url,
    );
    std::fs::write(root.path().join("config.yaml"), cfg).unwrap();

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.yaml",
        "--session",
        "new",
        "--profile",
        "lead",
        "--prompt",
        "go",
    ]);
    lh_testkit::succeeded(&crate::command::output(&mut command));

    let requests = provider.finish();
    let req = body(&requests[0]);
    let tools = req["tools"].to_string();
    assert!(
        tools.contains("Mounts for `read` as MOUNT/PATH: docs."),
        "{tools}"
    );
    assert!(!tools.contains("SKILL.md"), "{tools}");
    assert!(!tools.contains("`load` with `/`"), "{tools}");
    assert_eq!(
        said(&requests[0]),
        ["[`agent` profiles: quiet (Quiet helper)]", "go"]
    );
}

#[test]
fn a_shell_word_session_reads_as_the_id_of_the_session_it_runs_for() {
    let calls = json!([shell_call("box", 0, "one", "true")]);
    let provider = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let root = tempdir();
    let mut p = profile("m", &provider.url);
    // The wrapper prints the word it was given in place of `$session`.
    let wrapper = ["/bin/sh", "-c", "printf '%s' \"$0\"", "$session"];
    p["shells"] = json!([shell_entry("box", json!({"command": wrapper}))]);
    p["policy"] = json!({"box": "allow"});
    write(&root.path().join("config.json"), single(p));

    let mut command = crate::lh(root.path());
    command.args([
        "run",
        "--config",
        "config.json",
        "--session",
        "new",
        "--prompt",
        "go",
    ]);
    let result = crate::command::output(&mut command);
    lh_testkit::succeeded(&result);

    let said = String::from_utf8(result.stderr).unwrap();
    let session = said.lines().find_map(|line| line.strip_prefix("session "));
    let session = session.expect("a new session says its id");
    let requests = provider.finish();
    assert_eq!(tool_said(&requests[1]), format!("exit 0\n\n{session}"));

    // What the session says it runs through keeps the word, so a copy of it
    // runs as itself.
    let notes = said_text(&requests[0]);
    assert!(notes.contains("$session"), "{notes}");
    assert!(!notes.contains(session), "{notes}");
}

/// Every message the request carries, as one text.
fn said_text(request: &Captured) -> String {
    said(request).join("\n")
}
