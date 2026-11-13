fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    lh_testkit::until(|| unsafe { libc::kill(pid, 0) } != 0)
}

/// Writes `dir/config`: profile `lead`, the default, may start `worker`
/// children, and each talks to its own peer. Both add fields to each profile.
fn team(dir: &Path, (lead, worker): (&Peer, &Peer), (more, extra): (Value, Value)) {
    // A team's commands run through the POSIX shell, as `configure` says.
    let shell = lh_testkit::sh();
    let mut config = json!({"default":"lead","allow_http":true,
        "policy":{"shell":"allow","agent":"allow"},
        "profiles":{
            "lead":{"endpoint":lead.url,"model":"lead-model","agents":["worker"],
                "shell":shell},
            "worker":{"endpoint":worker.url,"model":"worker-model","shell":shell}}});
    for (profile, fields) in [("lead", more), ("worker", extra)] {
        for (key, value) in fields.as_object().unwrap() {
            config["profiles"][profile][key] = value.clone();
        }
    }
    write(&dir.join("config"), config);
}
fn agent(index: usize, id: &str, arguments: Value) -> Value {
    tool_call(index, id, "agent", arguments)
}
/// The lead's reply that starts child `w` as call `send` and waits for it.
fn delegate() -> Vec<u8> {
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let calls = json!([
        agent(0, "send", start),
        agent(1, "wait", json!({"wait":["w"]}))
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
    let go = dir.join("go");
    format!("sh -c 'until [ -e {} ]; do sleep 0.01; done'", go.display())
}
fn until(what: &str, done: impl Fn() -> bool) {
    assert!(lh_testkit::until(done), "{what} never came");
}
fn logs(dir: &Path, text: &str) -> bool {
    lh_testkit::until(|| fs::read_to_string(log_path(dir)).is_ok_and(|log| log.contains(text)))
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
        agent(0, "W", json!({"name":"W","profile":"worker","prompt":"x"})),
        agent(
            1,
            "wrong",
            json!({"name":"w","profile":"lead","prompt":"x"})
        ),
        agent(2, "again", json!({"name":"w","prompt":"again"})),
        agent(3, "wait2", json!({"wait":["w"]})),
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
#[ignore = "gap: G07 agent final-answer/wait/stop and running-cap semantics differ"]
fn a_wait_returns_when_one_child_is_done_and_leaves_the_rest_running() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let calls = json!([
        agent(
            0,
            "start-a",
            json!({"name":"a","profile":"a","prompt":"look"})
        ),
        agent(
            1,
            "start-b",
            json!({"name":"b","profile":"b","prompt":"look too"})
        ),
        agent(2, "wait", json!({"wait":["a","b"]})),
    ]);
    let stop = json!([agent(0, "stop-b", json!({"name":"b","stop":true}))]);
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
    let shell = lh_testkit::sh();
    write(
        &dir.join("config"),
        json!({
            "default": "lead",
            "allow_http": true,
            "policy": {"shell": "allow", "agent": "allow"},
            "profiles": {
                "lead": {"endpoint": lead.url, "model": "lead-model",
                    "agents": ["a", "b"], "shell": shell},
                "a": {"endpoint": first.url, "model": "a-model", "shell": shell},
                "b": {"endpoint": second.url, "model": "b-model", "shell": shell},
            }
        }),
    );
    lh_testkit::succeeded(&run(dir, "delegate"));
    let lead = lead.finish();
    // The result carries the exit line first, then what the wait says: the wait
    // ended on the child that finished, and named one still running and how to
    // wait for it again.
    let answer = tool_result(&lead[1], "wait");
    for said in [
        "a is done; the others still run",
        "{\"wait\": [\"b\"]}",
        "a (a): done",
        "b (b): running",
    ] {
        assert!(answer.contains(said), "{answer}");
    }
    assert!(tool_result(&lead[2], "stop-b").contains("b stopped"));
    first.finish();
    second.stop();
}

#[test]
#[ignore = "gap: G04 live owner retains its config, policy and environment across submissions"]
fn new_children_inherit_the_parent_shell_and_existing_children_keep_their_own() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let send = |name: &str, prompt: &str, id: &str| {
        let start = json!({"name":name,"profile":"worker","prompt":prompt});
        let wait = agent(1, &format!("wait-{id}"), json!({"wait":[name]}));
        response(&chat(Some(json!([
            agent(0, &format!("send-{id}"), start),
            wait
        ]))))
    };
    let lead = Peer::start(vec![
        send("w", "first child turn", "first"),
        finished(),
        send("w", "existing child turn", "existing"),
        send("fresh", "new child turn", "fresh"),
        finished(),
    ]);
    let worker = Peer::start(probes(&["first", "existing", "fresh"]));
    let keys = (
        json!({"api_key_command":"printf synthetic-lead"}),
        json!({"api_key_command":"printf synthetic-worker"}),
    );
    team(dir, (&lead, &worker), keys);
    let mut config = config_of(dir);
    let inherited = probe("parent-saved");
    config["profiles"]["lead"]["shell"] = lh_testkit::shell(&inherited);
    write(&dir.join("config"), &config);
    lh_testkit::succeeded(&run(dir, "delegate first"));
    let parent_before = read(dir, "session/conversation.jsonl");
    let child_path = crate::command::path(dir, "session/agents/w/conversation.jsonl");
    assert_eq!(child_log(dir, "w")[0]["shell"], inherited);
    let edited = edited_session_header(&fs::read(&child_path).unwrap(), |header| {
        header["shell"] = probe("child-saved");
    });
    fs::write(&child_path, &edited).unwrap();
    for profile in ["lead", "worker"] {
        config["profiles"][profile]["shell"] = lh_testkit::shell(&probe(profile));
    }
    write(&dir.join("config"), config);
    let prompt = "delegate after config and profile edits";
    lh_testkit::succeeded(&run_with(dir, prompt, &["--profile", "lead"]));
    assert!(read(dir, "session/conversation.jsonl").starts_with(&parent_before));
    assert!(fs::read(&child_path).unwrap().starts_with(&edited));
    assert_eq!(child_log(dir, "w")[0]["shell"], probe("child-saved"));
    assert_eq!(child_log(dir, "fresh")[0]["shell"], inherited);
    let (lead, worker) = (lead.stop(), worker.stop());
    assert_eq!((lead.len(), worker.len()), (5, 6));
    for (index, id, name) in [
        (1, "first", "parent-saved"),
        (3, "existing", "child-saved"),
        (5, "fresh", "parent-saved"),
    ] {
        let expected = format!("exit 0\n\n{}", probed(name, "probe"));
        assert_eq!(tool_result(&worker[index], id), expected);
        assert!(worker[index].head.contains("Bearer synthetic-worker"));
    }
    assert!(tool_result(&lead[3], "wait-existing").contains("w (worker): done"));
    assert!(tool_result(&lead[4], "wait-fresh").contains("fresh (worker): done"));
    assert_prefix_stable("chat_completions", &lead);
    // The shell tool names the session's shell: the edit changes the prefix.
    for turn in worker.chunks(2) {
        assert_prefix_stable("chat_completions", turn);
    }
}

#[test]
#[ignore = "gap: G07 agent final-answer/wait/stop and running-cap semantics differ"]
fn a_final_answer_while_children_run_becomes_a_recorded_wait() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let send = response(&chat(Some(json!([agent(0, "send", start)]))));
    let lead = Peer::start(vec![send, finished(), finished()]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    team(dir, (&lead, &worker), (json!({}), json!({})));
    let mut parent = spawned(dir, "delegate");
    assert!(logs(dir, "lh-wait-1"), "the wait never came");
    fs::write(dir.join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(0));
    let calls: Vec<Value> = (of_type(&log(dir), "message").into_iter())
        .flat_map(|record| record["message"]["tool_calls"].as_array().cloned())
        .flatten()
        .collect();
    let wait = calls.iter().find(|call| call["id"] == "lh-wait-1").unwrap();
    assert_eq!(wait["function"]["arguments"], r#"{"wait":["w"]}"#);
    let answer = tool_result(&lead.finish()[2], "lh-wait-1");
    assert!(answer.contains("w (worker): done"), "{answer}");
    assert_eq!(worker.finish().len(), 2);
}

#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn automatic_compaction_keeps_a_live_child_outside_the_summary() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let wire = "chat_completions";
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let lead = Peer::start(vec![
        reported(wire, &chat(Some(json!([agent(0, "send", start)]))), 10000),
        answer(wire, "the summary"),
        reported(wire, &chat(None), 1),
        reported(wire, &chat(None), 1),
    ]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    team(
        dir,
        (&lead, &worker),
        (json!({"compact_threshold":10000}), json!({})),
    );
    let mut parent = spawned(dir, "delegate");
    // Inspect when the parent needs its child's result, before releasing it.
    // Always release/reap it before asserting the compaction's ordering.
    let waiting = logs(dir, "lh-wait-1");
    let before = fs::read_to_string(log_path(dir)).unwrap_or_default();
    fs::write(dir.join("go"), "").unwrap();
    let exit = exited(&mut parent);
    assert!(waiting, "the parent never waited");
    assert_eq!(exit, Some(0));
    let before: Vec<Value> = before
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let at = |test: &dyn Fn(&Value) -> bool| before.iter().position(test);
    let edit =
        at(&|r| r["type"] == "edit").expect("summary finished without waiting for the child");
    assert!(at(&|r| r["message"]["prompt"] == "resume").is_none());
    let wait = at(&|r| r["message"]["tool_calls"][0]["id"] == "lh-wait-1").unwrap();
    assert!(edit < wait);
    let lead = lead.finish();
    assert_eq!(lead.len(), 4);
    assert!(tool_result(&lead[3], "lh-wait-1").contains("w (worker): done"));
    assert_eq!(worker.finish().len(), 2);
}

#[test]
#[ignore = "gap: G07 agent final-answer/wait/stop and running-cap semantics differ"]
fn a_running_child_shows_status_stops_and_counts_toward_the_cap() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let started = dir.join("started");
    let command = format!("sh -c 'touch {}; exec sleep 60'", started.display());
    let first = json!({"name":"a","profile":"worker","prompt":"look"});
    let second = json!({"name":"b","profile":"worker","prompt":"look too"});
    let replies = [
        chat(Some(json!([
            agent(0, "a", first),
            agent(1, "b", second),
            agent(2, "status", json!({"wait":["a"],"timeout":0})),
        ]))),
        chat(Some(json!([
            agent(0, "stop", json!({"name":"a","stop":true})),
            agent(1, "again", json!({"name":"a","stop":true})),
            agent(2, "after", json!({"wait":[],"timeout":0})),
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
        (
            1,
            "b",
            "1 child already running, the most this profile allows",
        ),
        (1, "status", "a (worker): running"),
        (2, "stop", "a stopped"),
        (2, "again", "a is idle: nothing to stop"),
        (2, "after", "a (worker): stopped · 1 turn"),
    ] {
        let result = tool_result(&lead[n], id);
        assert!(result.contains(text), "{result}");
    }
    assert_eq!(child_log(dir, "a").last().unwrap()["error"], "Cancelled");
    assert!(!crate::command::path(dir, "session/agents/b").exists());
    assert_eq!(worker.finish().len(), 1);
}

#[test]
#[ignore = "gap: G08 child approval outcome and headless lifetime differ"]
fn a_run_exits_4_when_a_child_needs_an_approval() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished()]);
    let worker = Peer::start(vec![calling("pwd", "pwd")]);
    // The worker's rules are empty, so its command asks.
    team(dir, (&lead, &worker), (json!({}), json!({"policy":{}})));
    assert_eq!(run(dir, "delegate").status.code(), Some(4));
    let answer = tool_result(&lead.finish()[1], "wait");
    // A session given by path names its child by path, which reopens it.
    let reopen = format!(
        "`lh --session {}`",
        crate::command::path(dir, "session/agents/w").display()
    );
    let says = format!("w (worker): needs approval: the user can give it in {reopen}");
    assert!(answer.contains(&says), "{answer}");
    assert_eq!(
        child_log(dir, "w").last().unwrap()["outcome"],
        "approval_required"
    );
    assert_eq!(worker.finish().len(), 1);
}

#[test]
#[ignore = "gap: G08 child approval outcome and headless lifetime differ"]
fn a_run_that_needs_an_approval_lets_its_children_finish() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let start = json!({"name":"w","profile":"worker","prompt":"look"});
    let send = response(&chat(Some(json!([agent(0, "send", start)]))));
    let lead = Peer::start(vec![send, calling("pwd", "pwd")]);
    let worker = Peer::start(vec![calling("hold", &hold(dir)), finished()]);
    // The lead may start children, but its own command asks.
    let lead_policy = json!({"policy":{"agent":"allow"}});
    team(dir, (&lead, &worker), (lead_policy, json!({})));
    let mut parent = spawned(dir, "delegate");
    until("the ask", || {
        let asked = |line: &str| line.contains(r#""type":"policy""#) && line.contains("pwd");
        fs::read_to_string(log_path(dir)).is_ok_and(|log| log.lines().any(asked))
    });
    // The lead stopped for its approval, but waits for the child, which
    // finishes once let go: its `completed` below is the proof.
    assert_eq!(parent.try_wait().unwrap(), None);
    fs::write(dir.join("go"), "").unwrap();
    assert_eq!(exited(&mut parent), Some(4));
    assert_eq!(child_log(dir, "w").last().unwrap()["outcome"], "completed");
    assert_eq!(worker.finish().len(), 2);
    assert_eq!(lead.finish().len(), 2);
}

/// Two interrupts cancel the linked tree; a hangup only detaches the caller
/// until a terminal cancels the parent and its children. After an explicit
/// cancellation, neither the command nor either turn survives.
#[test]
#[ignore = "gap: G14 cross-process child cancellation and detach scenario needs new attach orchestration"]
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
    if signal == libc::SIGINT {
        // A second cancel stops the children the first left running. A
        // different signal is never merged with the first one pending.
        self::signal(&parent.child, libc::SIGTERM);
    }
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
        let (config, session) = (dir.join("config"), crate::command::path(dir, "session"));
        let args = [
            "--config",
            config.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
        ];
        let mut terminal = crate::tui::Pty::start(dir, &args);
        // The child's own row, with what it does and how long: the parent
        // shows no request of its own while it waits.
        terminal.until("w · tool · ");
        // A child wait is busy but has no model request/activity row; the
        // new real view attached to this exact still-running session.
        assert!(alive());
        // The first cancel ends the parent's wait, never its child; the
        // second stops the child too.
        terminal.send(b"\x03");
        terminal.until("stopping · 1 child still running · cancel again to stop them");
        assert!(alive());
        terminal.send(b"\x03");
        terminal.until("cancelled · ");
        terminal.idle();
        terminal.quit();
    }
    assert!(gone(pid), "the grandchild's command outlived the tree");
    for log in ["session", "session/agents/w"] {
        let last = records(&crate::command::path(dir, log).join("log.jsonl"))
            .pop()
            .unwrap();
        let ended = [&last["type"], &last["error"]];
        assert_eq!(ended, ["done", "Cancelled"], "{log}");
    }
    assert_eq!(lead.finish().len(), 1);
    assert_eq!(worker.finish().len(), 1);
}

#[test]
fn a_child_never_sees_its_own_key_or_the_parents() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let lead = Peer::start(vec![delegate(), finished()]);
    let worker = Peer::start(vec![calling("env", "sh -c 'env'"), finished()]);
    let lead_key = json!({"api_key_command":"printf synthetic-lead-key"});
    let worker_key = json!({"api_key_command":"printf synthetic-worker-key","policy":allow()});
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
