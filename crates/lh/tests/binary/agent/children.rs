fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    lh_testkit::until(|| unsafe { libc::kill(pid, 0) } != 0)
}

/// Writes `dir/config`: profile `lead`, the default, may start `worker`
/// children, and each talks to its own peer. Both add fields to each profile.
fn team(dir: &Path, (lead, worker): (&Peer, &Peer), (more, extra): (Value, Value)) {
    // A team's commands run through the POSIX shell, as `configure` says.
    let shells = lh_testkit::default_shell(lh_testkit::sh());
    let policy = json!({"shell": "allow", "agent": "allow"});
    let mut lead_p = lh_testkit::profile("lead-model", &lead.url);
    lead_p["model"]["provider"]["allow_http"] = json!(true);
    lead_p["shells"] = shells.clone();
    lead_p["policy"] = policy.clone();
    lead_p["agents"] = json!(["worker"]);
    let mut worker_p = lh_testkit::profile("worker-model", &worker.url);
    worker_p["model"]["provider"]["allow_http"] = json!(true);
    worker_p["shells"] = shells;
    worker_p["policy"] = policy;
    lh_testkit::merge_profile(&mut lead_p, more);
    lh_testkit::merge_profile(&mut worker_p, extra);
    write(
        &dir.join("config"),
        json!({
            "default": "lead",
            "profiles": {
                "lead": lead_p,
                "worker": worker_p,
            },
        }),
    );
}
fn agent(index: usize, id: &str, arguments: Value) -> Value {
    tool_call(index, id, "agent", arguments)
}
/// The lead's reply that starts child `w` as call `send`.
fn delegate() -> Vec<u8> {
    let start = json!({"action": "send", "name": "w", "profile": "worker", "prompt": "look"});
    let calls = json!([agent(0, "send", start)]);
    response(&chat(Some(calls)))
}
fn calling(id: &str, command: &str) -> Vec<u8> {
    response(&chat(Some(json!([call(0, id, command)]))))
}
fn finished() -> Vec<u8> {
    response(&chat(None))
}
fn hold(dir: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let go = dir.join("go");
    let path = std::ffi::CString::new(go.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid path and plain mode; cancellation, not elapsed time, releases it.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    format!("cat {}", go.display())
}
fn until(what: &str, done: impl Fn() -> bool) {
    assert!(lh_testkit::until(done), "{what} never came");
}
fn reply_to(stream: &mut std::net::TcpStream, reply: &[u8]) {
    use std::io::Write;
    let _ = stream.write_all(reply);
}
fn child_ended(dir: &Path, name: &str, outcome: &str) -> bool {
    let path = crate::command::session(dir).join(format!("agents/{name}/log.jsonl"));
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let last = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .next_back();
    last.is_some_and(|last| last["type"] == "done" && last["outcome"] == outcome)
}
fn digest(captured: &lh_testkit::Captured) -> String {
    items(captured)
        .into_iter()
        .rev()
        .find_map(|item| {
            (item["role"] == "user")
                .then(|| item["content"].as_str())
                .flatten()
                .filter(|text| text.contains("Child completions arrived:"))
                .map(str::to_owned)
        })
        .expect("a completion digest")
}
fn wait_woken(dir: &Path, done: usize, completions: usize) {
    until("the parent to wake on its children", || {
        let log = log(dir);
        of_type(&log, "done").len() >= done
            && of_type(&log, "completion").len() >= completions
    });
}

fn spawned(dir: &Path, prompt: &str) -> lh_testkit::Child {
    (turned(dir, prompt))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}
fn child_log(dir: &Path, name: &str) -> Vec<Value> {
    records(&crate::command::session(dir).join(format!("agents/{name}/log.jsonl")))
}

/// A child runs with its own profile and policy, and its answer comes to an
/// idle parent as one digest naming a loadable stored answer; it keeps its
/// name and profile across turns.
#[test]
fn a_child_runs_with_its_own_profile_and_policy_and_its_answer_comes_as_a_completion() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let others = json!([
        agent(0, "W", json!({"action": "send", "name": "W", "profile": "worker", "prompt": "x"})),
        agent(
            1,
            "wrong",
            json!({"action": "send", "name": "w", "profile": "lead", "prompt": "x"})
        ),
        agent(2, "again", json!({"action": "send", "name": "w", "prompt": "again"})),
    ]);
    let replies = vec![
        delegate(),
        finished(),
        finished(),
        response(&chat(Some(others))),
        finished(),
        finished(),
    ];
    let lead = Peer::start(replies);
    let (first_started_tx, first_started) = std::sync::mpsc::channel();
    let (first_release_tx, first_release) = std::sync::mpsc::channel();
    let (second_release_tx, second_release) = std::sync::mpsc::channel();
    let worker = Peer::serve(3, move |n, stream| match n {
        0 => reply_to(stream, &calling("pwd", "pwd")),
        1 => {
            first_started_tx.send(()).unwrap();
            first_release.recv_timeout(lh_testkit::HANG).unwrap();
            reply_to(stream, &finished());
        }
        _ => {
            second_release.recv_timeout(lh_testkit::HANG).unwrap();
            reply_to(stream, &finished());
        }
    });
    // A hidden profile still starts as a child.
    let deny = json!({"policy":{"shell":"deny"},"hidden":true});
    team(dir, (&lead, &worker), (json!({}), deny));
    lh_testkit::succeeded(&run(dir, "delegate"));
    first_started.recv_timeout(lh_testkit::HANG).unwrap();
    first_release_tx.send(()).unwrap();
    wait_woken(dir, 2, 1);
    lh_testkit::succeeded(&run(dir, "more"));
    second_release_tx.send(()).unwrap();
    wait_woken(dir, 4, 2);
    let (lead, worker) = (lead.finish(), worker.finish());
    assert_eq!(worker.len(), 3);
    assert_eq!(body(&lead[0])["model"], "lead-model");
    assert_eq!(body(&worker[0])["model"], "worker-model");
    assert!(declared(&lead[0]).contains(&"agent".to_owned()));
    // The worker may start no children, and its own rule denies the
    // command the lead's rules allow.
    assert!(!declared(&worker[0]).contains(&"agent".to_owned()));
    let denied = tool_result(&worker[1], "pwd");
    assert!(denied.starts_with("not run: denied by policy"), "{denied}");
    let says = |n: usize, id: &str, text: &str| {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    };
    says(1, "send", "w (worker) is on it");
    let first = digest(&lead[2]);
    assert!(first.contains("w (worker): done · 1 turn"), "{first}");
    assert!(first.contains("full answer stored as \"agent-w-"), "{first}");
    assert!(first.contains("preview: finished"), "{first}");
    says(4, "W", "differs only in case from w: use w");
    says(4, "wrong", "w runs profile \"worker\": leave profile out");
    says(4, "again", "w (worker) is on it");
    let second = digest(&lead[5]);
    assert!(second.contains("w (worker): done · 2 turns"), "{second}");
    // The parent logs whom it sent; the child keeps its own session. Only
    // `w` was started: each message logs it under its own name.
    let log = log(dir);
    let children = of_type(&log, "child");
    assert_eq!(children.len(), 2, "{children:?}");
    let child = (&children[0]["name"], &children[0]["profile"]);
    assert_eq!(child, (&json!("w"), &json!("worker")));
    assert_eq!(children[0]["dispatch"]["tool_call_id"], "send");
    assert!(
        children
            .iter()
            .all(|r| r["name"] == "w" && r["profile"] == "worker")
    );
    let child = child_log(dir, "w");
    assert_eq!(of_type(&child, "settings")[0]["profile"], "worker");
}

#[test]
fn one_child_finishing_while_another_runs_wakes_the_parent_to_stop_it() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let calls = json!([
        agent(
            0,
            "start-a",
            json!({"action": "send", "name": "a", "profile": "a", "prompt": "look"})
        ),
        agent(
            1,
            "start-b",
            json!({"action": "send", "name": "b", "profile": "b", "prompt": "look too"})
        ),
    ]);
    let stop = json!([
        agent(0, "stop-b", json!({"action": "stop", "name": "b"})),
        agent(1, "stop-a", json!({"action": "stop", "name": "a"})),
    ]);
    let lead = Peer::start(vec![
        response(&chat(Some(calls))),
        finished(),
        // What the model does with the completion: it acts on `a` and stops `b`.
        response(&chat(Some(stop))),
        finished(),
    ]);
    let (release_a_tx, release_a_rx) = std::sync::mpsc::channel();
    let first = Peer::serve(2, move |n, stream| {
        let reply = match n {
            0 => calling("go", "true"),
            _ => {
                release_a_rx.recv_timeout(lh_testkit::HANG).unwrap();
                finished()
            }
        };
        reply_to(stream, &reply);
    });
    // The second child holds until a file that never comes, so it still runs
    // when its sibling is done.
    let second = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    let shells = lh_testkit::default_shell(lh_testkit::sh());
    let policy = json!({"shell": "allow", "agent": "allow"});
    let member = |model: &str, endpoint: &str| {
        let mut p = lh_testkit::profile(model, endpoint);
        p["model"]["provider"]["allow_http"] = json!(true);
        p["shells"] = shells.clone();
        p["policy"] = policy.clone();
        p
    };
    let mut lead_p = member("lead-model", &lead.url);
    lead_p["agents"] = json!(["a", "b"]);
    write(
        &dir.join("config"),
        json!({
            "default": "lead",
            "profiles": {
                "lead": lead_p,
                "a": member("a-model", &first.url),
                "b": member("b-model", &second.url),
            }
        }),
    );
    lh_testkit::succeeded(&run(dir, "delegate"));
    release_a_tx.send(()).unwrap();
    wait_woken(dir, 2, 1);
    until("b stops", || child_ended(dir, "b", "cancelled"));
    let lead = lead.finish();
    // The digest names only the finished child, and its loadable answer.
    let answer = digest(&lead[2]);
    assert!(answer.contains("a (a): done · 1 turn"), "{answer}");
    assert!(answer.contains("full answer stored as "), "{answer}");
    assert!(!answer.contains("b (b): done"), "{answer}");
    assert!(tool_result(&lead[3], "stop-b").contains("b is stopping"));
    assert!(
        tool_result(&lead[3], "stop-a").contains("a is idle: nothing to stop"),
        "a finished before the model stopped it"
    );
    first.finish();
    second.stop();
}

#[test]
fn a_running_child_stops_and_counts_toward_the_cap() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let started = dir.join("started");
    let command = format!("sh -c 'touch {}; exec sleep 60'", started.display());
    let first = json!({"action": "send", "name": "a", "profile": "worker", "prompt": "look"});
    let second = json!({"action": "send", "name": "b", "profile": "worker", "prompt": "look too"});
    let lead = Peer::serve(3, move |n, stream| {
        // The lead stops the child only once its command runs.
        if n == 1 {
            until("the command", || started.exists());
        }
        let reply = match n {
            0 => response(&chat(Some(json!([
                agent(0, "a", first.clone()),
                agent(1, "b", second.clone()),
            ])))),
            1 => response(&chat(Some(json!([
                agent(0, "stop", json!({"action": "stop", "name": "a"})),
            ])))),
            _ => finished(),
        };
        reply_to(stream, &reply);
    });
    let worker = Peer::start(vec![calling("sleep", &command)]);
    let cap = json!({"max_running_agents":1});
    team(dir, (&lead, &worker), (cap, json!({})));
    lh_testkit::succeeded(&run(dir, "delegate"));
    let lead = lead.finish();
    for (n, id, text) in [
        (1, "a", "a (worker) is on it"),
        (1, "b", "1 agents already running under"),
        (2, "stop", "a is stopping"),
    ] {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    }
    until("a stops", || child_ended(dir, "a", "cancelled"));
    assert_eq!(child_log(dir, "a").last().unwrap()["outcome"], "cancelled");
    assert!(!crate::command::path(dir, "session/agents/b").exists());
    assert_eq!(worker.finish().len(), 1);
}

/// One interrupt cancels the linked tree; a hangup only detaches the caller
/// until a terminal cancels the parent and its children. After an explicit
/// cancellation, neither the command nor either turn survives.
#[test]
fn a_hangup_detaches_until_a_terminal_cancels_and_an_interrupt_stops_the_tree() {
    for signal in [libc::SIGHUP, libc::SIGINT] {
        stopped_by(signal);
    }
}
fn stopped_by(signal: libc::c_int) {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    // The parent turn stays active on a command of its own while the child
    // runs, so cancelling the tree ends both.
    let start = json!({"action": "send", "name": "w", "profile": "worker", "prompt": "look"});
    let calls = json!([
        agent(0, "send", start),
        call(1, "sleep", "sleep 60"),
    ]);
    let lead = Peer::start(vec![response(&chat(Some(calls)))]);
    let wait = "sh -c 'printf $$ > grandchild; exec sleep 60'";
    let worker = Peer::start(vec![calling("wait", wait)]);
    team(dir, (&lead, &worker), (json!({}), json!({})));
    let mut parent = RunningScript {
        child: spawned(dir, "delegate"),
        root: dir.into(),
    };
    let mut pid = None;
    let started = lh_testkit::until(|| {
        let text = fs::read_to_string(dir.join("grandchild")).unwrap_or_default();
        pid = text.parse::<libc::pid_t>().ok();
        pid.is_some()
    });
    assert!(started, "the grandchild never started");
    let pid = pid.unwrap();
    // SAFETY: signal 0 only probes the command PID reported by this fixture.
    let alive = || unsafe { libc::kill(pid, 0) } == 0;
    // A closed terminal or killed tmux pane hangs up; Ctrl-C interrupts.
    self::signal(&parent.child, signal);
    assert_eq!(exited(&mut parent.child), Some(130));
    if signal == libc::SIGHUP {
        // The caller exited, but its accepted tree must still be live and
        // pending. HUP is neither permission nor cancellation.
        assert!(alive(), "hangup stopped accepted work");
        for log in ["session", "session/agents/w"] {
            let active = records(&crate::command::path(dir, log).join("log.jsonl"));
            assert!(!of_type(&active, "started").is_empty(), "{log}");
            assert!(of_type(&active, "done").is_empty(), "hangup ended {log}");
        }
        let session = crate::command::session(dir);
        let id = session.file_name().unwrap().to_str().unwrap();
        crate::attach::stop_tree(dir, &dir.join("daemon"), id);
    }
    assert!(gone(pid), "the grandchild's command outlived the tree");
    // The command dies before its turn's last record is written: wait for it.
    for log in ["session", "session/agents/w"] {
        let mut last = Value::Null;
        lh_testkit::until(|| {
            let all = records(&crate::command::path(dir, log).join("log.jsonl"));
            last = all.last().cloned().unwrap_or_default();
            last["type"] == "done"
        });
        let ended = [&last["type"], &last["outcome"]];
        assert_eq!(ended, ["done", "cancelled"], "{log}");
    }
    assert_eq!(lead.finish().len(), 1);
    assert_eq!(worker.finish().len(), 1);
}

/// A client that only goes on with a session holds no prompt of its own, and
/// an id of none: what a signal ends is the turn it went on with, which the
/// session stops, and with it the children that turn began.
#[test]
fn a_continue_client_stops_the_turn_it_went_on_with_and_its_children() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let wait = "sh -c 'printf $$ > grandchild; exec sleep 60'";
    let refused = b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let lead = Peer::start(vec![refused, calling("wait", wait)]);
    let worker = Peer::start(vec![]);
    team(dir, (&lead, &worker), (json!({}), json!({})));

    // The session's first turn ends unfinished: the model refused it, and
    // that is a turn a client can go on with.
    let first = run(dir, "first");
    assert!(!first.status.success());

    // The next client goes on with the session and sends no prompt: its
    // request is the `Continue`, which names no prompt of its own.
    let mut command = lh(dir);
    command.args([
        "run",
        "--config",
        "config",
        "--session",
        "./session",
        "--continue",
    ]);
    let mut client = command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let mut pid = None;
    let started = lh_testkit::until(|| {
        pid = fs::read_to_string(dir.join("grandchild"))
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok());
        pid.is_some()
    });
    assert!(started, "the turn's command never started");
    let pid = pid.unwrap();

    // Ctrl-C mid-turn, and the turn the client went on with ends with the
    // command it began.
    // SAFETY: the child is not reaped, so its PID is still this fixture's.
    assert_eq!(unsafe { libc::kill(client.id() as libc::pid_t, libc::SIGINT) }, 0);
    assert_eq!(exited(&mut client), Some(130));
    assert!(gone(pid), "the command outlived the turn it was begun by");

    // The turn's own end is the session's: it is written after the client
    // goes, so it is waited for on the log.
    let log = crate::command::session(dir).join("log.jsonl");
    let mut last = Value::Null;
    lh_testkit::until(|| {
        last = records(&log).last().cloned().unwrap_or_default();
        last["type"] == "done"
    });
    assert_eq!([&last["type"], &last["outcome"]], ["done", "cancelled"]);
    assert_eq!(lead.finish().len(), 2, "the turn was asked for");
}

#[test]
fn a_child_never_sees_its_own_key_or_the_parents() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished(), finished()]);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = Peer::serve(2, move |n, stream| {
        let reply = match n {
            0 => calling("env", "sh -c 'env'"),
            _ => {
                release_rx.recv_timeout(lh_testkit::HANG).unwrap();
                finished()
            }
        };
        reply_to(stream, &reply);
    });
    let lead_key = json!({"model": {"provider": {"api_key_command": "printf synthetic-lead-key"}}});
    let worker_key = json!({"model": {"provider": {"api_key_command": "printf synthetic-worker-key"}}, "policy": allow()});
    team(dir, (&lead, &worker), (lead_key, worker_key));
    let mut command = turned(dir, "delegate");
    command.env("LH_TEST_KEPT", "kept");
    lh_testkit::succeeded(&crate::command::output(&mut command));
    release_tx.send(()).unwrap();
    wait_woken(dir, 2, 1);
    let (lead, worker) = (lead.finish(), worker.finish());
    assert_eq!(lead.len(), 3);
    assert_eq!(worker.len(), 2);
    // Each profile's requests carry its own key.
    assert!(lead[0].head.contains("Bearer synthetic-lead-key"));
    assert!(worker[0].head.contains("Bearer synthetic-worker-key"));
    // The child's command gets lh's environment whole, and neither key.
    let env = tool_result(&worker[1], "env");
    assert!(
        env.starts_with("exit 0") && env.contains("LH_TEST_KEPT=kept"),
        "{env}"
    );
    // Without the rest: it holds the environment of whoever runs the tests.
    for key in ["synthetic-lead-key", "synthetic-worker-key"] {
        assert!(!env.contains(key), "{key} reached the child's command");
    }
}

/// `--auto` is the session tree's, kept in its log rather than held by a
/// process: a child runs under the same tree, so what its own profile would
/// ask about runs while what it denies stays denied, and a copy of the
/// session keeps auto, as the copy's log holds the tree the first did.
#[test]
fn auto_belongs_to_the_session_so_a_child_keeps_the_deny_and_runs_its_ask() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished(), finished()]);
    let calls = json!([
        call(0, "blocked", "touch blocked"),
        call(1, "asked", "touch asked"),
    ]);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = Peer::serve(2, move |n, stream| {
        let reply = match n {
            0 => response(&chat(Some(calls.clone()))),
            _ => {
                release_rx.recv_timeout(lh_testkit::HANG).unwrap();
                finished()
            }
        };
        reply_to(stream, &reply);
    });
    // The child's own layer: one command denied, another asked about.
    let own = json!({"policy": {"shell": {"touch blocked": "deny", "touch asked": "ask"}}});
    team(dir, (&lead, &worker), (json!({}), own));
    lh_testkit::succeeded(&run_with(dir, "go", &["--auto"]));
    release_tx.send(()).unwrap();
    wait_woken(dir, 2, 1);
    let (lead, worker) = (lead.finish(), worker.finish());
    assert_eq!(lead.len(), 3);
    assert_eq!(worker.len(), 2);
    let denied = tool_result(&worker[1], "blocked");
    assert!(
        denied.starts_with("not run: denied by policy"),
        "deny rule must stay enforced for a child of --auto: {denied}"
    );
    assert!(!dir.join("blocked").exists());
    assert_eq!(tool_result(&worker[1], "asked"), "exit 0");
    assert!(dir.join("asked").exists());

    // A child's log holds the tree it runs under, which is the root's.
    let grant = child_log(dir, "w")
        .into_iter()
        .find(|record| record["type"] == "grant")
        .unwrap();
    assert_eq!(grant["tree"]["auto"], json!(true), "{grant}");

    // A copy of the session keeps that tree in its own log: auto is not
    // something the copying process was told, but what the session holds.
    let session = crate::command::session(dir);
    let id = session.file_name().unwrap().to_str().unwrap();
    let mut command = crate::lh(dir);
    command.args(["fork", id, "--state-dir", "daemon", "--config", "config"]);
    let forked = crate::command::output(&mut command);
    lh_testkit::succeeded(&forked);
    let copy = String::from_utf8(forked.stdout).unwrap();
    let copy = copy.trim_end();
    let copied = records(&dir.join("daemon/sessions").join(copy).join("log.jsonl"));
    let grant = copied
        .iter()
        .find(|record| record["type"] == "grant")
        .unwrap();
    assert_eq!(grant["tree"]["auto"], json!(true), "{grant}");
}
