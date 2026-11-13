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
