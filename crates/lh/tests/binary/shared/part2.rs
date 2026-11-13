#[test]
#[ignore = "gap: G14 cross-process child cancellation and detach scenario needs new attach orchestration"]
fn direct_multiline_child_input_is_delivered_once_before_the_parent_wait_finishes() {
    let tmp = lh_testkit::tempdir();
    let lead = vec![
        delegate("initial delegated child prompt"),
        chat(None, "parent waited for the user intervention"),
    ];
    let lead = Provider::start(lead);
    let worker = [
        "child reply before queued intervention",
        "child handled the complete multiline intervention",
    ];
    let worker = Provider::start(worker.iter().map(|text| chat(None, text)).collect());
    team(tmp.path(), &lead, &worker, json!({"shell":"allow"}));
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"delegate and wait for all accepted child work\r");
    lead.arrived(0, &mut [&mut a]);
    lead.reply();
    worker.arrived(0, &mut [&mut a]);
    let parent = session_path(tmp.path());
    let child = parent.join("agents/w");
    let mut b = Pty::start(tmp.path(), &["--session", child.to_str().unwrap()]);
    b.until_running();
    let _cleanup = CancelOnPanic::new(&[(&a, &parent), (&b, &child)]);
    let queued = "user intervention first line\nsecond line must stay exact";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    b.until("» user intervention first line …");
    assert_eq!(users(&log(&child)), ["initial delegated child prompt"]);
    b.quit();
    worker.reply();
    worker.arrived(1, &mut [&mut a]);
    let both = ["initial delegated child prompt", queued];
    assert_eq!(users(&log(&child)), both);
    let waiting = log(&parent);
    assert!(of(&waiting, "done").is_empty());
    assert!(
        !waiting
            .iter()
            .any(|r| r["message"]["tool_call_id"] == "wait")
    );
    worker.reply();
    lead.arrived(1, &mut [&mut a]);
    lead.reply();
    a.until("parent waited for the user intervention");
    a.idle();
    a.quit();

    let parent_records = log(&parent);
    let child_records = log(&child);
    completed(&parent_records, 1);
    completed(&child_records, 1);
    assert_eq!(users(&child_records), both);
    let parent_requests = lead.finish();
    let child_requests = worker.finish();
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(child_requests.len(), 2);
    assert_eq!(prompts(&child_requests[1]), both);
    let waited = tool_text(&parent_requests[1], "wait");
    assert!(
        waited.contains("child handled the complete multiline intervention"),
        "{waited}"
    );
    assert!(waited.contains("the user sent it 1 message"), "{waited}");
}

#[test]
#[ignore = "gap: G14 cross-process child cancellation and detach scenario needs new attach orchestration"]
fn parent_cancellation_stops_linked_but_not_later_independent_child_work() {
    let tmp = lh_testkit::tempdir();
    let lead = vec![
        delegate("linked child assignment"),
        chat(None, "cancelled parent must not receive this answer"),
    ];
    let lead = Provider::start(lead);
    let worker = [
        "linked child must not complete",
        "independent child survived later parent cancellation",
    ];
    let worker = Provider::start(worker.iter().map(|text| chat(None, text)).collect());
    team(tmp.path(), &lead, &worker, json!({"shell":"allow"}));
    let mut a = Pty::start(tmp.path(), &[]);
    a.until(&ready());
    a.send(b"delegate linked work\r");
    lead.arrived(0, &mut [&mut a]);
    lead.reply();
    worker.arrived(0, &mut [&mut a]);
    let parent = session_path(tmp.path());
    let child = parent.join("agents/w");
    let child_id = format!("{}/w", parent.file_name().unwrap().to_str().unwrap());
    a.send(format!("/session {child_id}\r").as_bytes());
    // The delegating row already named the child; the switch's own note is the
    // second time it is drawn.
    a.until(&format!("session {child_id}"));
    a.until(&format!("session {child_id}"));
    a.quit();

    // Reopen only after navigation and the last view's detach. Receiving a new
    // stream delta through the original request positively proves survival.
    let mut b = Pty::start(tmp.path(), &["--session", child.to_str().unwrap()]);
    b.until_running();
    worker.stream_text(0, "linked child survived navigation and detach");
    b.until("linked child survived navigation and detach");
    for session in [&parent, &child] {
        assert!(of(&log(session), "done").is_empty());
    }
    let mut controller = Pty::start(tmp.path(), &["--session", parent.to_str().unwrap()]);
    // The parent's turn runs: the call it waits on keeps the phase in the
    // top rule, folded under its block's header.
    controller.until_running();
    let _cleanup = CancelOnPanic::new(&[(&controller, &parent), (&b, &child)]);
    controller.send(b"\x03");
    controller.until("stopping · 1 child still running · cancel again to stop them");
    worker.stream_text(0, "linked child goes on after the first cancel");
    b.until("linked child goes on after the first cancel");
    controller.send(b"\x03");
    controller.until("cancelled · ");
    b.until("cancelled · ");
    controller.idle();
    b.idle();
    // A view draws the turn's `Done` from the log a poll before it stops
    // treating the run it saw as its own: no phase in the top rule is what
    // says the next prompt is admitted, rather than refused as the turn that
    // just ended. Both prompts below follow this cancellation.
    for view in [&mut controller, &mut b] {
        view.idle();
    }
    worker.expect_closed();
    for session in [&parent, &child] {
        let records = log(session);
        let done = of(&records, "done");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["error"], "Cancelled");
        assert!(done[0]["outcome"].is_null());
    }

    // The old delegation has ended. Starting ordinary work in the now-idle
    // child must not inherit a cancellation link from a later parent turn.
    b.send(b"independent child user task\r");
    worker.arrived(1, &mut [&mut controller, &mut b]);
    b.until_running();
    controller.send(b"another parent task to cancel\r");
    lead.arrived(1, &mut [&mut controller, &mut b]);
    controller.until_running();
    controller.send(b"\x03");
    controller.until("cancelled · ");
    controller.idle();
    lead.expect_closed();
    worker.reply();
    b.until("independent child survived later parent cancellation");
    b.idle();
    controller.quit();
    b.quit();

    let parent_records = log(&parent);
    let child_records = log(&child);
    assert_eq!(of(&parent_records, "started").len(), 2);
    let parent_done = of(&parent_records, "done");
    assert_eq!(parent_done.len(), 2);
    assert!(parent_done.iter().all(|r| r["error"] == "Cancelled"));
    assert_eq!(of(&child_records, "started").len(), 2);
    let child_done = of(&child_records, "done");
    assert_eq!(child_done.len(), 2);
    assert_eq!(child_done[0]["error"], "Cancelled");
    assert_eq!(child_done[1]["outcome"], "completed");
    assert!(child_done[1]["error"].is_null());
    let both = ["linked child assignment", "independent child user task"];
    assert_eq!(users(&child_records), both);
    assert_eq!(lead.finish().len(), 2);
    assert_eq!(worker.finish().len(), 2);
}

fn blocked<T>(result: &std::io::Result<T>) -> bool {
    matches!(result, Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
}

/// The shipped MCP worker, with a lifetime witness owned by its actual process.
/// Ordinary test runs do nothing. In fixture mode, dropping the test's socket
/// on panic also ends this process instead of leaving an orphaned MCP server.
#[test]
fn mcp_lifetime_server() {
    let Some(path) = std::env::var_os("LH_SHARED_MCP_LIFETIME") else {
        return;
    };
    let mut lifetime = UnixStream::connect(path).unwrap();
    lifetime
        .write_all(&std::process::id().to_be_bytes())
        .unwrap();
    let _watch = thread::spawn(move || {
        let _ = lifetime.read(&mut [0]);
        std::process::exit(0);
    });
    lh_testkit::mcp_server();
}

#[test]
#[ignore = "gap: G18 concurrent terminal input and MCP lifetime need daemon-backed PTY orchestration"]
fn linked_child_keeps_one_actual_mcp_process_across_turns_and_views_then_reaps_it() {
    let echo = |id: &str, marker: &str| {
        let call = json!({"index":0,"id":id,"type":"function","function":{
            "name":"mcp","arguments":json!({"server":"fake","tool":"echo",
                "arguments":{"marker":marker}}).to_string()}});
        let delta = json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
        response(&(events(&[delta]) + "data: [DONE]\n\n"))
    };
    for cancel in [false, true] {
        let tmp = lh_testkit::tempdir();
        let socket = tmp.path().join("mcp-lifetime.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let received = tmp.path().join("mcp-received.jsonl");
        let clock = lh_testkit::clock(tmp.path());
        let server = "tui::shared::mcp_lifetime_server";
        let command = lh_testkit::mcp_command(server, &received, &clock, "2025-06-18");
        let again = delegate_named("second child MCP assignment", "send-again", "wait-again");
        let lead = vec![delegate("first child MCP assignment"), again];
        let lead = Provider::start(
            [
                lead,
                vec![chat(None, "parent completed both MCP delegations")],
            ]
            .concat(),
        );
        let (one, two) = (
            chat(None, "first child MCP turn finished"),
            chat(None, "second child MCP turn finished"),
        );
        let worker = vec![
            echo("echo-one", "mcp-turn-one"),
            one,
            echo("echo-two", "mcp-turn-two"),
            two,
        ];
        let worker = Provider::start(worker);
        team(tmp.path(), &lead, &worker, json!({"mcp":"allow"}));
        let (config, mut value) = config_file(tmp.path());
        value["profiles"]["worker"]["mcp"] = json!(["fake echo"]);
        value["mcp_servers"] = json!({"fake":{"command":command}});

        write(&config, value);
        let env = [("LH_SHARED_MCP_LIFETIME", socket.to_str().unwrap())];
        let mut a = Pty::with_env(tmp.path(), &[], &env);
        a.until(&ready());
        a.send(b"delegate two MCP turns\r");
        lead.arrived(0, &mut [&mut a]);
        lead.reply();
        worker.arrived(0, &mut [&mut a]);
        let parent = session_path(tmp.path());
        let child = parent.join("agents/w");
        let _cleanup = CancelOnPanic::new(&[(&a, &parent)]);
        let mut b = Pty::with_env(tmp.path(), &["--session", child.to_str().unwrap()], &env);
        b.until_running();
        worker.reply();
        worker.arrived(1, &mut [&mut a, &mut b]);

        // The post-tool request proves echo really ran. Capture the lifetime
        // connection of that executable, not an Arc or a UI ownership proxy.
        let mut accepted = None;
        assert!(lh_testkit::until(|| match listener.accept() {
            Ok((stream, _)) => accepted.replace(stream).is_none(),
            other if blocked(&other) => false,
            Err(error) => panic!("MCP lifetime accept: {error}"),
        }));
        let mut lifetime = accepted.unwrap();
        lifetime.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let mut pid = [0; 4];
        lifetime.read_exact(&mut pid).unwrap();
        let pid = u32::from_be_bytes(pid);
        assert!(pid > 0);
        lifetime.set_nonblocking(true).unwrap();
        let assert_alive = |lifetime: &mut UnixStream| {
            let result = lifetime.read(&mut [0]);
            assert!(
                blocked(&result),
                "MCP process {pid} exited while retained: {result:?}"
            );
        };
        assert_alive(&mut lifetime);
        worker.reply();
        lead.arrived(1, &mut [&mut a, &mut b]);
        b.until("first child MCP turn finished");
        b.idle();
        b.quit();
        completed(&log(&child), 1);
        // With zero child views and no child turn, the still-running parent
        // delegation must retain the process for the next child turn.
        assert_alive(&mut lifetime);
        b = Pty::with_env(tmp.path(), &["--session", child.to_str().unwrap()], &env);
        b.until("first child MCP turn finished");
        b.idle();
        lead.reply();
        worker.arrived(2, &mut [&mut a, &mut b]);
        b.until("second child MCP assignment");
        worker.reply();
        worker.arrived(3, &mut [&mut a, &mut b]);
        assert_alive(&mut lifetime);
        let rpc = lh_testkit::records(&received);
        assert_eq!(
            rpc.iter().filter(|r| r["method"] == "initialize").count(),
            1
        );
        let calls = rpc.iter().filter(|r| r["method"] == "tools/call");
        let markers: Vec<_> = calls.map(|r| &r["params"]["arguments"]["marker"]).collect();
        assert_eq!(markers, ["mcp-turn-one", "mcp-turn-two"]);
        assert!(blocked(&listener.accept()), "another MCP process connected");

        if cancel {
            // Cancel while the second accepted child turn still awaits its
            // provider response, not merely after the whole task ended.
            b.quit();
            assert_alive(&mut lifetime);
            a.send(b"\x03");
            a.until("stopping · 1 child still running · cancel again to stop them");
            a.send(b"\x03");
            a.until("cancelled · ");
            a.idle();
            worker.expect_closed();
            // The parent never joins its stopped child (Agents::stop): the
            // child appends its own Done after its request is abandoned.
            assert!(lh_testkit::until(|| of(&log(&child), "done").len() == 2));
            let records = log(&child);
            let done = of(&records, "done");
            assert_eq!(done[0]["outcome"], "completed");
            assert_eq!(done[1]["error"], "Cancelled");
        } else {
            worker.reply();
            lead.arrived(2, &mut [&mut a, &mut b]);
            b.until("second child MCP turn finished");
            b.idle();
            b.quit();
            completed(&log(&child), 2);
            assert_alive(&mut lifetime);
            lead.reply();
            a.until("parent completed both MCP delegations");
            a.idle();
            completed(&log(&parent), 1);
        }
        // The parent terminal stays open: child-resource cleanup cannot rely
        // on exiting every view or shutting down the whole runtime. The worker
        // never closes this socket itself while serving MCP; EOF means exit.
        let ended = || match lifetime.read(&mut [0]) {
            Ok(0) => true,
            other if blocked(&other) => false,
            other => panic!("MCP process {pid} lifetime: {other:?}"),
        };
        assert!(
            lh_testkit::until(ended),
            "MCP process {pid} outlived quiescence (cancel={cancel})"
        );
        a.quit();
        let parent_requests = lead.finish();
        let child_requests = worker.finish();
        assert_eq!(parent_requests.len(), if cancel { 2 } else { 3 });
        assert_eq!(child_requests.len(), 4);
        assert!(tool_text(&child_requests[1], "echo-one").contains("mcp-turn-one"));
        assert!(tool_text(&child_requests[3], "echo-two").contains("mcp-turn-two"));
        if !cancel {
            let waited = tool_text(&parent_requests[2], "wait-again");
            assert!(
                waited.contains("second child MCP turn finished"),
                "{waited}"
            );
        }
    }
}
