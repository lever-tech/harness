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
/// The lead's reply that starts child `w` as call `send` and waits for it.
fn delegate() -> Vec<u8> {
    let start = json!({"action": "send", "name": "w", "profile": "worker", "prompt": "look"});
    let calls = json!([
        agent(0, "send", start),
        agent(1, "wait", json!({"action": "wait", "names": ["w"]}))
    ]);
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

fn spawned(dir: &Path, prompt: &str) -> std::process::Child {
    (turned(dir, prompt))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}
fn child_log(dir: &Path, name: &str) -> Vec<Value> {
    records(&crate::command::session(dir).join(format!("agents/{name}/log.jsonl")))
}

/// A child runs with its own profile and policy, and wait gives its answer;
/// it keeps its name and profile across turns.
#[test]
fn a_child_runs_with_its_own_profile_and_policy_and_wait_gives_its_answer() {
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
        agent(3, "wait2", json!({"action": "wait", "names": ["w"]})),
    ]);
    let replies = vec![
        delegate(),
        finished(),
        response(&chat(Some(others))),
        finished(),
    ];
    let lead = Peer::start(replies);
    let worker = Peer::start(vec![calling("pwd", "pwd"), finished(), finished()]);
    // A hidden profile still starts as a child.
    let deny = json!({"policy":{"shell":"deny"},"hidden":true});
    team(dir, (&lead, &worker), (json!({}), deny));
    lh_testkit::succeeded(&run(dir, "delegate"));
    lh_testkit::succeeded(&run(dir, "more"));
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
    says(1, "wait", "w (worker): done · 1 turn");
    says(1, "wait", "finished");
    says(3, "W", "differs only in case from w: use w");
    says(3, "wrong", "w runs profile \"worker\": leave profile out");
    says(3, "again", "w (worker) is on it");
    says(3, "wait2", "w (worker): done · 2 turns");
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
fn a_wait_returns_when_one_child_is_done_and_leaves_the_rest_running() {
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
        agent(2, "wait", json!({"action": "wait", "names": ["a","b"]})),
    ]);
    let stop = json!([agent(0, "stop-b", json!({"action": "stop", "name": "b"}))]);
    let lead = Peer::start(vec![
        response(&chat(Some(calls))),
        // What the model does with the answer: it acts on `a` and stops `b`.
        response(&chat(Some(stop))),
        finished(),
    ]);
    let first = Peer::start(vec![calling("go", "true"), finished()]);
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
    let lead = lead.finish();
    // The result carries the exit line first, then what the wait says: the wait
    // ended on the child that finished, and named one still running and how to
    // wait for it again.
    let answer = tool_result(&lead[1], "wait");
    for said in ["a (a): done", "b (b): running"] {
        assert!(answer.contains(said), "{answer}");
    }
    assert!(tool_result(&lead[2], "stop-b").contains("b is stopping"));
    first.finish();
    second.stop();
}

#[test]
fn a_running_child_shows_status_stops_and_counts_toward_the_cap() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let started = dir.join("started");
    let command = format!("sh -c 'touch {}; exec sleep 60'", started.display());
    let first = json!({"action": "send", "name": "a", "profile": "worker", "prompt": "look"});
    let second = json!({"action": "send", "name": "b", "profile": "worker", "prompt": "look too"});
    let replies = [
        chat(Some(json!([
            agent(0, "a", first),
            agent(1, "b", second),
            agent(2, "status", json!({"action": "status", "names": ["a"]})),
        ]))),
        chat(Some(json!([
            agent(0, "stop", json!({"action": "stop", "name": "a"})),
            agent(1, "wait-stopped", json!({"action": "wait", "names": ["a"]})),
            agent(2, "again", json!({"action": "stop", "name": "a"})),
            agent(3, "after", json!({"action": "status"})),
        ]))),
        chat(None),
    ];
    let lead = Peer::serve(3, move |n, stream| {
        // The lead stops the child only once its command runs.
        if n == 1 {
            until("the command", || started.exists());
        }
        use std::io::Write;
        let _ = stream.write_all(&response(&replies[n]));
    });
    let worker = Peer::start(vec![calling("sleep", &command)]);
    let cap = json!({"max_running_agents":1});
    team(dir, (&lead, &worker), (cap, json!({})));
    lh_testkit::succeeded(&run(dir, "delegate"));
    let lead = lead.finish();
    for (n, id, text) in [
        (1, "b", "1 agents already running under"),
        (1, "status", "a (worker): running"),
        (2, "stop", "a is stopping"),
        (2, "again", "a is idle: nothing to stop"),
        (2, "after", "a (worker): stopped · 1 turn"),
    ] {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    }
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
    let lead = Peer::start(vec![delegate()]);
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
    let lead = Peer::start(vec![delegate(), finished()]);
    let worker = Peer::start(vec![calling("env", "sh -c 'env'"), finished()]);
    let lead_key = json!({"model": {"provider": {"api_key_command": "printf synthetic-lead-key"}}});
    let worker_key = json!({"model": {"provider": {"api_key_command": "printf synthetic-worker-key"}}, "policy": allow()});
    team(dir, (&lead, &worker), (lead_key, worker_key));
    let mut command = turned(dir, "delegate");
    command.env("LH_TEST_KEPT", "kept");
    lh_testkit::succeeded(&crate::command::output(&mut command));
    let (lead, worker) = (lead.finish(), worker.finish());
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
    let lead = Peer::start(vec![delegate(), finished()]);
    let calls = json!([
        call(0, "blocked", "touch blocked"),
        call(1, "asked", "touch asked"),
    ]);
    let worker = Peer::start(vec![response(&chat(Some(calls))), finished()]);
    // The child's own layer: one command denied, another asked about.
    let own = json!({"policy": {"shell": {"touch blocked": "deny", "touch asked": "ask"}}});
    team(dir, (&lead, &worker), (json!({}), own));
    lh_testkit::succeeded(&run_with(dir, "go", &["--auto"]));

    let worker = worker.finish();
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
